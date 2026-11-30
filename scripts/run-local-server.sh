#!/usr/bin/env bash
# Run llm-wiki-server on this computer for testing, with the LLM and embedding
# settings of the desktop app (read from its settings file, never printed).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
STATE="${LLM_WIKI_DESKTOP_STATE:-$HOME/Library/Application Support/com.llmwiki.app/app-state.json}"
set -a
# shellcheck disable=SC1091
source "$ROOT/server.local.env"
set +a
pick() { python3 -c "import json,sys; v=json.load(open(sys.argv[1])).get(sys.argv[2]); print(json.dumps(v) if v else '')" "$STATE" "$1"; }
if [ -f "$STATE" ]; then
  export LLM_WIKI_LLM="${LLM_WIKI_LLM:-$(pick llmConfig)}"
  export LLM_WIKI_EMBEDDING="${LLM_WIKI_EMBEDDING:-$(pick embeddingConfig)}"
fi
exec "${LLM_WIKI_SERVER_BIN:-$ROOT/src-tauri/target/debug/llm-wiki-server}"
