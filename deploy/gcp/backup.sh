#!/usr/bin/env bash
# Nightly backup to Cloud Storage: a Postgres dump and the workspace files.
# Installed as a cron job by vm-startup.sh. Keeps 30 days of dumps (bucket
# lifecycle rule set by deploy.sh).
set -euo pipefail
BUCKET="$(curl -s -H 'Metadata-Flavor: Google' http://metadata.google.internal/computeMetadata/v1/instance/attributes/backup-bucket)"
STAMP="$(date -u +%Y%m%d-%H%M%S)"
cd /srv/llm-wiki/app/deploy/gcp
docker compose -f docker-compose.gcp.yml exec -T db pg_dump -U llmwiki -Fc llmwiki \
  | gcloud storage cp - "gs://${BUCKET}/postgres/llmwiki-${STAMP}.dump"
gcloud storage rsync --recursive --delete-unmatched-destination-objects /srv/llm-wiki/data "gs://${BUCKET}/data"
echo "backup ${STAMP} done"
