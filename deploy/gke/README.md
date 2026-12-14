# Memoryx on Google Kubernetes Engine (GKE)

Template manifests: every value in CAPITALS (`PROJECT_ID`, `REGION`, `TAG`,
`memoryx.example.com`, passwords) is a placeholder to replace.

```
Users / agents ──HTTPS──▶ GKE Ingress (managed certificate, static IP)
                                │
                     memoryx-server ×2 ──── Cloud SQL Auth Proxy ──▶ Cloud SQL PostgreSQL 16 (pgvector)
                     (web app, API, /mcp)                          
                        │      │  └── Cloud Storage bucket (project files + history, via Workload Identity)
                        │      └── memoryx-neo4j (StatefulSet, Cypher)
                        ▲
                memoryx-worker ×1–6 (HPA)          memoryx-mineru (optional, GPU node pool)
```

| File | What |
|---|---|
| `namespace.yaml` | Namespace `memoryx` |
| `serviceaccount.yaml` | Kubernetes service account bound to a Google service account (Workload Identity) |
| `configmap.yaml` | Non-secret settings |
| `secret.example.yaml` | Template for `memoryx-secrets`; create the real one yourself |
| `server.yaml` | Server Deployment (2 replicas) with the Cloud SQL Auth Proxy sidecar, Service, PodDisruptionBudget |
| `worker.yaml` | Ingest worker Deployment + HorizontalPodAutoscaler |
| `neo4j.yaml` | Neo4j Community StatefulSet with a 20 GB disk |
| `ingress.yaml` | Ingress, managed certificate, HTTPS redirect, 1-hour backend timeout |
| `mineru.yaml` | Optional MinerU on a GPU node pool (not applied by default) |
| `kustomization.yaml` | `kubectl apply -k deploy/gke` |

## Why these pieces

- **Cloud SQL for PostgreSQL 16** supports the `vector` extension; the server
  creates it on first start (`CREATE EXTENSION IF NOT EXISTS vector`).
- **Cloud Storage for project files** (`LLM_WIKI_STORAGE=gs://…`): the server
  signs in through the GKE metadata server (Workload Identity), so no key
  file. With it, server replicas share files and history, and live events
  travel between replicas through Postgres. Without a bucket, run one replica
  with a persistent volume instead of `emptyDir`.
- **Neo4j** cannot be started by the server here (no Docker in pods), so it
  runs as its own StatefulSet; the server reaches it at `LLM_WIKI_NEO4J`.
- **MinerU** needs a GPU; without it PDFs are read with PDFium.

## One-time setup (gcloud)

```bash
PROJECT_ID=my-project REGION=asia-south1
gcloud services enable container.googleapis.com sqladmin.googleapis.com artifactregistry.googleapis.com

# Images
gcloud artifacts repositories create memoryx --repository-format=docker --location=$REGION
gcloud builds submit --tag $REGION-docker.pkg.dev/$PROJECT_ID/memoryx/server:TAG --file Dockerfile.server .
gcloud builds submit --tag $REGION-docker.pkg.dev/$PROJECT_ID/memoryx/worker:TAG --file Dockerfile.worker .

# Database (private IP), database and user
gcloud sql instances create memoryx-db --database-version=POSTGRES_16 --region=$REGION \
  --tier=db-custom-2-7680 --network=default --no-assign-ip
gcloud sql databases create llmwiki --instance=memoryx-db
gcloud sql users create llmwiki --instance=memoryx-db --password='DB_PASSWORD'

# Files bucket and the server's Google service account
gcloud storage buckets create gs://$PROJECT_ID-memoryx-files --location=$REGION --uniform-bucket-level-access
gcloud iam service-accounts create memoryx-server
gcloud projects add-iam-policy-binding $PROJECT_ID --role roles/cloudsql.client \
  --member serviceAccount:memoryx-server@$PROJECT_ID.iam.gserviceaccount.com
gcloud storage buckets add-iam-policy-binding gs://$PROJECT_ID-memoryx-files --role roles/storage.objectAdmin \
  --member serviceAccount:memoryx-server@$PROJECT_ID.iam.gserviceaccount.com
gcloud iam service-accounts add-iam-policy-binding memoryx-server@$PROJECT_ID.iam.gserviceaccount.com \
  --role roles/iam.workloadIdentityUser --member "serviceAccount:$PROJECT_ID.svc.id.goog[memoryx/memoryx-server]"

# Cluster (Autopilot has Workload Identity on), static IP for the Ingress
gcloud container clusters create-auto memoryx --region=$REGION
gcloud compute addresses create memoryx-ip --global
```

## Deploy

1. Replace the placeholders in the YAML files (or use a kustomize overlay).
2. Create the namespace and the secret (see `secret.example.yaml`):
   `kubectl apply -f namespace.yaml && kubectl -n memoryx create secret generic memoryx-secrets …`
3. `kubectl apply -k deploy/gke`
4. Point the domain's DNS at the `memoryx-ip` address. The managed
   certificate becomes active once DNS resolves (can take 15–60 minutes).
5. Open `https://memoryx.example.com` and sign in as the admin.

Agents connect exactly as on any host: an `lwk_` API key from Settings → API +
MCP, the base URL `https://memoryx.example.com`, and either the SDKs
(`sdk/python`, `sdk/js`) or the hosted MCP endpoint `/mcp`.
