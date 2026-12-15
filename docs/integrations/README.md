# Integrations

Memoryx is the memory layer for an agent. The framework still owns the conversation and the model. This app stores what the user told the agent, recalls it on the next turn, and keeps document evidence on separate calls so a preference is never cited as a source.

Every guide uses the same loop:

1. Search memories for this user, agent, and run.
2. Put that block in the framework's system message and let the framework model answer.
3. Store the turn. With `infer` on, the project chat model extracts durable facts and can replace an older memory.

Wiki pages, source passages, and knowledge-graph facts stay on `search_wiki`, `search_sources`, and `search_graph`. Those results name a file. Memories do not.

## Run every guide

The desktop API listens on `http://127.0.0.1:19828` when Settings → API + MCP is enabled. The hosted web app uses a personal key (`lwk_...`) and `http://127.0.0.1:8080` in the local server setup. A hosted key stores memories for the account that owns the key. `user_id` is kept on the desktop and on a self-hosted server that is not pinning the caller. `agent_id` and `run_id` are kept in both places.

```bash
pip install -e "sdk/python[langchain,langgraph,openai-agents]"
cd sdk/js && npm install && npm run build

export LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080
export LLM_WIKI_API_TOKEN=lwk_...
export LLM_WIKI_PROJECT_ID=prj_...

python docs/integrations/execute_guides.py
```

CrewAI is the same file on Python 3.12:

```bash
LLM_WIKI_ONLY=crewai python3.12 docs/integrations/execute_guides.py
```

The model inside the script is a local function, so the run checks the memory round trip without a second API key. Replace that function with the framework's model in production. The script prints one section per guide. A full transcript is in [recorded-run.md](recorded-run.md).

`execute_guides.py` deletes the memory ids it created when `LLM_WIKI_KEEP` is unset. It does not call delete-all.

## Guides

| Guide | Use it when |
| --- | --- |
| [LangChain](langchain.md) | A chain retrieves context, the model answers, and the turn is stored. The same client also exposes memory and evidence as tools. |
| [LangGraph](langgraph.md) | A graph node recalls, calls the graph model, and appends the reply. |
| [CrewAI](crewai.md) | A task description carries recalled memory, and the crew result is stored. Agents can also call memory tools. |
| [OpenAI Agents SDK](openai-agents.md) | An agent calls `search_memory` and `save_memory`. The tools close over the user, so the model cannot pass another user id. |
| [Vercel AI SDK](vercel-ai-sdk.md) | `chatTurn` searches, calls `generateText`, and stores the turn. |
| [Mastra](mastra.md) | Tools split recall (`remember`) from write (`memorize`), plus cited source and graph search. |
| [MCP](mcp.md) | Any MCP client — Cursor, Claude, or another agent — uses `llm_wiki_memory` without a framework SDK. |

## Shared client

```python
import os
from llmwiki import MemoryClient

os.environ["LLM_WIKI_API_TOKEN"] = "lwk_..."
client = MemoryClient(project_id="prj_...")
```

```ts
import { MemoryClient } from "llm-wiki-client"

const client = new MemoryClient({ projectId: "prj_..." })
```

`LLM_WIKI_API_BASE_URL`, `LLM_WIKI_API_TOKEN`, `LLM_WIKI_API_PREFIX`, and `LLM_WIKI_PROJECT_ID` fill the constructor when you omit those arguments. A token starting with `lwk_` calls `/api/v1/agent`. Any other token calls `/api/v1`.

Scopes are `user_id`, `agent_id`, and `run_id`. Empty fields are omitted. Search returns memories and past messages. Kinds are `fact`, `preference`, `procedure`, `project_context`, `correction`, `event`, and `commitment` (something done, promised or offered for the person, such as a ticket opened or a refund promised; open commitments are put in every context for that person).

`answer`, and `add` with messages, need a chat model on the project. Search and `add("one statement")` do not.
