#!/usr/bin/env bash
# Run the ingest worker against the local llm-wiki-server (server.local.env).
# Builds the worker bundle first if it is missing or older than the sources.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
set -a
# shellcheck disable=SC1091
source "$ROOT/server.local.env"
set +a
export LLM_WIKI_SERVER_URL="${LLM_WIKI_INTERNAL_URL:-http://127.0.0.1:8080}"
cd "$ROOT"
if [ ! -f dist-worker/ingest-worker.mjs ] || [ -n "$(find src -newer dist-worker/ingest-worker.mjs -name '*.ts' -print -quit)" ]; then
  npx vite build --config vite.worker.config.ts >/dev/null
fi
exec node dist-worker/ingest-worker.mjs
