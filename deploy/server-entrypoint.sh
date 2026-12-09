#!/bin/sh
set -eu

if [ "$(id -u)" = 0 ]; then
    # The platform attaches its disk after the image is built.
    data_dir=${LLM_WIKI_DATA_DIR:-/var/lib/llm-wiki/data}
    mkdir -p -- "$data_dir"
    if ! gosu llmwiki test -w "$data_dir"; then
        chown -- llmwiki "$data_dir"
    fi
    exec gosu llmwiki "$@"
fi

exec "$@"
