#!/usr/bin/env bash
# One-time setup of Agilitas-Mind on Google Cloud (re-runnable; existing
# resources are kept). Creates billable resources: run it only when you
# mean to.
#
#   PROJECT=my-project DOMAIN=wiki.example.com ADMIN_EMAIL=me@example.com \
#   LLM_JSON=./llm.json EMBEDDING_JSON=./embedding.json deploy/gcp/deploy.sh
#
# LLM_JSON / EMBEDDING_JSON: files with the same JSON as server.example.env.
# They go to Secret Manager and are never stored in the image or metadata.
set -euo pipefail
: "${PROJECT:?set PROJECT}" "${DOMAIN:?set DOMAIN}" "${ADMIN_EMAIL:?set ADMIN_EMAIL}"
: "${LLM_JSON:?set LLM_JSON (file)}" "${EMBEDDING_JSON:?set EMBEDDING_JSON (file)}"
REGION="${REGION:-asia-south1}"
ZONE="${ZONE:-${REGION}-a}"
ORG_NAME="${ORG_NAME:-My organization}"
MACHINE="${MACHINE:-e2-standard-2}"
DISK_GB="${DISK_GB:-50}"
BUCKET="${BUCKET:-${PROJECT}-llm-wiki}"
IMAGE="${REGION}-docker.pkg.dev/${PROJECT}/llm-wiki/server:$(git rev-parse --short HEAD)"
WORKER_IMAGE="${REGION}-docker.pkg.dev/${PROJECT}/llm-wiki/worker:$(git rev-parse --short HEAD)"
SA="llm-wiki-vm@${PROJECT}.iam.gserviceaccount.com"
g() { gcloud --project "$PROJECT" "$@"; }
cd "$(dirname "$0")/../.."

echo "== APIs"
g services enable compute.googleapis.com artifactregistry.googleapis.com cloudbuild.googleapis.com \
  secretmanager.googleapis.com storage.googleapis.com

echo "== Image (Cloud Build, ~20-30 min the first time)"
g artifacts repositories describe llm-wiki --location "$REGION" >/dev/null 2>&1 \
  || g artifacts repositories create llm-wiki --repository-format docker --location "$REGION"
g builds submit --config deploy/gcp/cloudbuild.yaml --substitutions "_IMAGE=${IMAGE},_WORKER_IMAGE=${WORKER_IMAGE}" .

echo "== Bucket for backups and deploy files"
g storage buckets describe "gs://${BUCKET}" >/dev/null 2>&1 \
  || g storage buckets create "gs://${BUCKET}" --location "$REGION" --uniform-bucket-level-access
cat > /tmp/llm-wiki-lifecycle.json <<'JSON'
{"rule":[{"action":{"type":"Delete"},"condition":{"age":30,"matchesPrefix":["postgres/"]}}]}
JSON
g storage buckets update "gs://${BUCKET}" --lifecycle-file /tmp/llm-wiki-lifecycle.json
g storage cp deploy/gcp/docker-compose.gcp.yml deploy/gcp/Caddyfile deploy/gcp/backup.sh "gs://${BUCKET}/deploy/"

echo "== Secrets"
put_secret() { # name, value-from-stdin
  if g secrets describe "$1" >/dev/null 2>&1; then
    [ "${2:-}" = keep ] && { cat >/dev/null; return; }
    g secrets versions add "$1" --data-file=-
  else
    g secrets create "$1" --replication-policy automatic --data-file=-
  fi
}
python3 -c "import secrets;print(secrets.token_urlsafe(24),end='')" | put_secret llm-wiki-db-password keep
python3 -c "import secrets;print(secrets.token_urlsafe(18),end='')" | put_secret llm-wiki-admin-password keep
python3 -c "import secrets;print(secrets.token_urlsafe(32),end='')" | put_secret llm-wiki-worker-token keep
put_secret llm-wiki-llm < "$LLM_JSON"
put_secret llm-wiki-embedding < "$EMBEDDING_JSON"

echo "== Service account"
g iam service-accounts describe "$SA" >/dev/null 2>&1 \
  || g iam service-accounts create llm-wiki-vm --display-name "Agilitas-Mind VM"
for s in llm-wiki-db-password llm-wiki-admin-password llm-wiki-worker-token llm-wiki-llm llm-wiki-embedding; do
  g secrets add-iam-policy-binding "$s" --member "serviceAccount:${SA}" --role roles/secretmanager.secretAccessor >/dev/null
done
g artifacts repositories add-iam-policy-binding llm-wiki --location "$REGION" \
  --member "serviceAccount:${SA}" --role roles/artifactregistry.reader >/dev/null
g storage buckets add-iam-policy-binding "gs://${BUCKET}" --member "serviceAccount:${SA}" --role roles/storage.objectAdmin >/dev/null
g projects add-iam-policy-binding "$PROJECT" --member "serviceAccount:${SA}" --role roles/logging.logWriter >/dev/null

echo "== Network"
g compute addresses describe llm-wiki-ip --region "$REGION" >/dev/null 2>&1 \
  || g compute addresses create llm-wiki-ip --region "$REGION"
IP=$(g compute addresses describe llm-wiki-ip --region "$REGION" --format 'value(address)')
g compute firewall-rules describe llm-wiki-web >/dev/null 2>&1 \
  || g compute firewall-rules create llm-wiki-web --allow tcp:80,tcp:443 --target-tags llm-wiki

echo "== Disk and VM"
g compute disks describe llm-wiki-data --zone "$ZONE" >/dev/null 2>&1 \
  || g compute disks create llm-wiki-data --zone "$ZONE" --size "${DISK_GB}GB" --type pd-balanced
METADATA="image=${IMAGE},worker-image=${WORKER_IMAGE},domain=${DOMAIN},admin-email=${ADMIN_EMAIL},org-name=${ORG_NAME},backup-bucket=${BUCKET},region=${REGION}"
if g compute instances describe llm-wiki --zone "$ZONE" >/dev/null 2>&1; then
  g compute instances add-metadata llm-wiki --zone "$ZONE" --metadata "$METADATA" --metadata-from-file startup-script=deploy/gcp/vm-startup.sh
  g compute ssh llm-wiki --zone "$ZONE" --command "sudo google_metadata_script_runner startup"
else
  g compute instances create llm-wiki --zone "$ZONE" --machine-type "$MACHINE" \
    --image-family debian-12 --image-project debian-cloud --boot-disk-size 30GB \
    --disk "name=llm-wiki-data,device-name=llm-wiki-data,mode=rw,auto-delete=no" \
    --address "$IP" --tags llm-wiki --service-account "$SA" --scopes cloud-platform \
    --shielded-secure-boot --metadata "$METADATA" --metadata-from-file startup-script=deploy/gcp/vm-startup.sh
fi

cat <<MSG

Done. Point an A record for ${DOMAIN} to ${IP}; Caddy gets the HTTPS
certificate once DNS resolves. Then open https://${DOMAIN} and sign in as
${ADMIN_EMAIL}. The admin password is in Secret Manager:
  gcloud --project ${PROJECT} secrets versions access latest --secret llm-wiki-admin-password
MSG
