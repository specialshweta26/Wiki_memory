#!/usr/bin/env bash
# Compute Engine startup script: installs Docker, mounts the data disk,
# writes secrets from Secret Manager, and starts the stack. Safe to re-run
# on every boot.
set -euo pipefail
meta() { curl -s -H 'Metadata-Flavor: Google' "http://metadata.google.internal/computeMetadata/v1/instance/attributes/$1"; }
secret() { gcloud secrets versions access latest --secret="$1"; }

# 1. Data disk at /srv/llm-wiki (formatted once).
DEV=/dev/disk/by-id/google-llm-wiki-data
if ! blkid "$DEV" >/dev/null 2>&1; then mkfs.ext4 -F "$DEV"; fi
mkdir -p /srv/llm-wiki
mountpoint -q /srv/llm-wiki || mount -o discard,defaults "$DEV" /srv/llm-wiki
grep -q llm-wiki-data /etc/fstab || echo "$DEV /srv/llm-wiki ext4 discard,defaults,nofail 0 2" >> /etc/fstab

# 2. Docker.
if ! command -v docker >/dev/null; then
  apt-get update && apt-get install -y ca-certificates curl git
  curl -fsSL https://get.docker.com | sh
fi
gcloud auth configure-docker "$(meta region)-docker.pkg.dev" --quiet

# 3. Secrets (never stored in the image or in metadata).
mkdir -p /srv/llm-wiki/secrets /srv/llm-wiki/data /srv/llm-wiki/postgres
chmod 700 /srv/llm-wiki/secrets
secret llm-wiki-db-password > /srv/llm-wiki/secrets/db_password
{
  echo "LLM_WIKI_DATABASE_URL=postgres://llmwiki:$(cat /srv/llm-wiki/secrets/db_password)@db/llmwiki"
  echo "LLM_WIKI_PUBLIC_URL=https://$(meta domain)"
  echo "LLM_WIKI_ORG_NAME=$(meta org-name)"
  echo "LLM_WIKI_ADMIN_EMAIL=$(meta admin-email)"
  echo "LLM_WIKI_ADMIN_PASSWORD=$(secret llm-wiki-admin-password)"
  echo "LLM_WIKI_LLM=$(secret llm-wiki-llm)"
  echo "LLM_WIKI_EMBEDDING=$(secret llm-wiki-embedding)"
  echo "LLM_WIKI_WORKER_TOKEN=$(secret llm-wiki-worker-token)"
  echo "LLM_WIKI_INTERNAL_URL=http://server:8080"
  echo "LLM_WIKI_STORAGE=gs://$(meta backup-bucket)/store"
} > /srv/llm-wiki/secrets/server.env
echo "LLM_WIKI_WORKER_TOKEN=$(secret llm-wiki-worker-token)" > /srv/llm-wiki/secrets/worker.env
chmod 600 /srv/llm-wiki/secrets/*
# The container runs as a non-root user; give it the data folder.
chown -R 10001:10001 /srv/llm-wiki/data

# 4. Compose files from the repository copy uploaded by deploy.sh.
mkdir -p /srv/llm-wiki/app/deploy/gcp
gcloud storage cp "gs://$(meta backup-bucket)/deploy/*" /srv/llm-wiki/app/deploy/gcp/
cd /srv/llm-wiki/app/deploy/gcp
chmod +x backup.sh
export LLM_WIKI_IMAGE="$(meta image)" LLM_WIKI_WORKER_IMAGE="$(meta worker-image)" LLM_WIKI_DOMAIN="$(meta domain)"
docker compose -f docker-compose.gcp.yml pull
docker compose -f docker-compose.gcp.yml up -d

# 5. Nightly backup at 02:30 UTC.
echo "30 2 * * * root /srv/llm-wiki/app/deploy/gcp/backup.sh >> /var/log/llm-wiki-backup.log 2>&1" > /etc/cron.d/llm-wiki-backup
