#!/usr/bin/env bash
# Run the mem0ai/memory-benchmarks LOCOMO harness (with harness/memory-benchmarks.patch
# applied) against one backend, with the settings used for the published comparison.
#
#   run_locomo.sh <mem0|wiki|cognee> <project-name> <output-dir> [extra harness args...]
#
# Environment:
#   BENCH                  path to the patched memory-benchmarks checkout (required)
#   PYTHON                 Python with the harness requirements (default: python3)
#   OPENAI_API_KEY         from $BENCH/.env or the environment
#   LLM_WIKI_API_BASE_URL  Agilitas-Mind web app server (default http://127.0.0.1:8080)
#   LLM_WIKI_API_TOKEN     an lwk_ agent key for that server (wiki backend)
#   LLM_WIKI_PROJECT_ID    project to store benchmark memories in (default "current")
#   COGNEE_ENV             env file for the Cognee container (default: scripts/cognee.env)
#
# Every backend gets the same input and budget: the same date-prefixed message
# stream in add calls of 2 messages, up to 100 retrieved items cut to an 8,000-
# character answer context, gpt-4o-mini as answerer and judge.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
: "${BENCH:?set BENCH to the patched memory-benchmarks checkout}"
PYTHON=${PYTHON:-python3}
backend=$1 name=$2 out=$3; shift 3
cd "$BENCH"
if [ -f .env ]; then set -a; . ./.env; set +a; fi
export LLM_WIKI_API_BASE_URL=${LLM_WIKI_API_BASE_URL:-http://127.0.0.1:8080}
export LLM_WIKI_PROJECT_ID=${LLM_WIKI_PROJECT_ID:-current}
COMMON=(--top-k 100 --top-k-cutoffs 100 --chunk-size 2 --context-char-budget 8000
        --answerer-model gpt-4o-mini --judge-model gpt-4o-mini --date-in-content)
case "$backend" in
  mem0) exec "$PYTHON" -m benchmarks.locomo.run --project-name "$name" --backend oss --output-dir "$out" "${COMMON[@]}" "$@" ;;
  wiki) exec "$PYTHON" -m benchmarks.locomo.run --project-name "$name" --backend wiki --output-dir "$out" "${COMMON[@]}" "$@" ;;
  cognee)
    # Linux container: Cognee's default graph store (ladybug) needs OpenSSL 3,
    # which a stock macOS lacks. Build: docker build -t locomo-cognee-runner docker/cognee-runner
    exec docker run --rm --name "locomo-$name" --env-file "${COGNEE_ENV:-$HERE/cognee.env}" \
      -e OPENAI_API_KEY -e LLM_API_KEY="$OPENAI_API_KEY" -e EMBEDDING_API_KEY="$OPENAI_API_KEY" \
      -v "$BENCH":/work -v "cognee-$name":/cognee locomo-cognee-runner \
      python -m benchmarks.locomo.run --project-name "$name" --backend cognee --output-dir "$out" "${COMMON[@]}" "$@" ;;
  *) echo "unknown backend: $backend (mem0, wiki or cognee)" >&2; exit 2 ;;
esac
