# MCP

Any MCP client gets Agilitas-Mind memory through the `llm_wiki_memory` tool. Cursor, Claude, and other agents use this when you do not want a framework SDK. The tool calls the same memory routes as `MemoryClient`.

## Overview

1. Run the MCP server from `mcp-server` against the desktop API or the hosted server.
2. The client calls `llm_wiki_memory` with an `action`.
3. Document questions use `llm_wiki_search_sources` and `llm_wiki_knowledge_graph`. Memory stays the fallible layer.

## Setup

Desktop: enable Settings → API + MCP, then point the client at the built server. Hosted: create a personal key in the web app and set `LLM_WIKI_API_BASE_URL` plus `LLM_WIKI_API_TOKEN`. Full client config is in [mcp-server/README.md](../../mcp-server/README.md).

```bash
cd mcp-server && npm install && npm run build
LLM_WIKI_API_TOKEN=lwk_... LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 \
  node dist/src/index.js
```

## Tool calls

`action` is `add`, `search`, `answer`, `list`, `history`, `update`, or `delete`. Search is the default.

Add one statement:

```json
{
  "name": "llm_wiki_memory",
  "arguments": {
    "project_id": "prj_...",
    "action": "add",
    "content": "I want aisle seats.",
    "user_id": "asha",
    "agent_id": "docs-guide"
  }
}
```

Search:

```json
{
  "name": "llm_wiki_memory",
  "arguments": {
    "project_id": "prj_...",
    "action": "search",
    "query": "aisle seat",
    "user_id": "asha",
    "agent_id": "docs-guide",
    "limit": 3
  }
}
```

Add from a conversation by passing `messages`. `infer` defaults to true, so the project chat model extracts memories and can replace an older one. `answer` asks a question from memories and past messages. `history` and `delete` take `memory_id`.

On a hosted key, memories are the key owner's even if `user_id` is set. `agent_id` and `run_id` still filter.

## Code execution

`execute_guides.py` performs that add and search through `MemoryClient`, which is the HTTP API behind `llm_wiki_memory`.

```bash
python docs/integrations/execute_guides.py
```

The `MCP llm_wiki_memory` section of [recorded-run.md](recorded-run.md) is the result: an `ADD` event, then the same sentence back from search.

## Related tools

- `llm_wiki_search_sources` — cited passages from original files.
- `llm_wiki_knowledge_graph` — typed facts with a file and page. `action` `search`, `status`, or `build`.
- `llm_wiki_search` — wiki search.
- `llm_wiki_chat` — the app's own answer endpoint.
