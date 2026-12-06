# llmwiki

Full setup, code, and a recorded run for each framework: [docs/integrations](../../docs/integrations/README.md).

Python client for the Agilitas-Mind memory API. It follows the same loop as the Mem0 framework guides: search before the model runs, then add the turn. Wiki search, source passages, and the knowledge graph are separate calls so document evidence stays citable.

The desktop app must be running with the local HTTP API enabled, or you point the client at a hosted server.

```bash
pip install -e sdk/python
# optional framework tools
pip install -e "sdk/python[langchain,crewai,openai-agents]"
```

```python
import os
from llmwiki import MemoryClient, chat_turn

os.environ["LLM_WIKI_API_TOKEN"] = "your-token"  # omit on the desktop when unauthenticated access is on
client = MemoryClient(project_id="current")  # or a project UUID

def generate(user_input: str, system: str) -> str:
    # system is empty when nothing relevant is stored.
    # Put it in the framework's system message. It is fallible context, not a source.
    return my_model(system, user_input)

reply = chat_turn(client, "How should I cite sources?", generate, user_id="asha").reply
```

`lwk_` keys use `/api/v1/agent`. Any other token uses `/api/v1`. `LLM_WIKI_API_BASE_URL`, `LLM_WIKI_API_TOKEN`, `LLM_WIKI_API_PREFIX`, and `LLM_WIKI_PROJECT_ID` fill the constructor when you omit those arguments.

A hosted key stores memories for the account that owns the key. `user_id` is honored on the desktop and on a self-hosted server.

## Any agent: `AgentMemory`

One object gives an agent both memories: what this user told it (`memory`), and an organization project it may cite (`knowledge`, optional). They can be different projects.

```python
from llmwiki import AgentMemory, MemoryClient

agent = AgentMemory(
    MemoryClient(project_id="prj_personal"),       # the user's memory
    MemoryClient(project_id="prj_company_docs"),   # organizational knowledge, or None
    user_id="asha", agent_id="support-bot",
    knowledge_name="the policy manuals",           # used in tool descriptions
    descriptions={"search_sources": "Search the HR policy manuals."},  # optional overrides
)

system = agent.instructions() + "\n\n" + agent.recall_prompt(user_input)  # before the model
...
agent.capture(user_input, reply)                                         # after the final reply
```

Tools: `search_memory`, `ask_memory` (multi-session and date questions, the same answer step LoCoMo was measured on), `save_memory` (with a kind), `correct_memory`, `forget_memory`, and with knowledge `search_sources`, `search_knowledge_graph`, `search_wiki`. Recall always includes standing preferences and corrections, not only memories that match the question. Tool errors come back as text, and correct/forget refuse ids that belong to another user or agent.

| Framework | Tools |
|---|---|
| LangChain / LangGraph | `langchain_agent_tools(agent)`; LangGraph also `recall_node(agent)` and `capture_node(agent)` |
| OpenAI Agents SDK | `openai_agent_tools(agent)` |
| CrewAI | `crewai_agent_tools(agent)` |
| Raw OpenAI / Anthropic clients | `agent.openai_functions()` or `agent.anthropic_tools()`, then `agent.call_tool(name, arguments)` |
| No tool calling | `agent.turn(user_input, generate)` |

[`examples/tutor_agent_langgraph.py`](examples/tutor_agent_langgraph.py) is a complete LangGraph agent built this way.

## One call before each turn: `context`

```python
found = client.context("What did we decide about Orion?", user_id="asha", max_tokens=1500)
prompt = f"{instructions}\n\n# What you know\n{found.context}"
```

It returns one block for the prompt, with these sections in order:
1. the person's profile;
2. knowledge-graph facts with their sources;
3. memories, including ones reached through graph links and the team's shared memories;
4. earlier messages;
5. document passages, only with `include=[..., "passages"]`.

The parts (`found.facts`, `found.memories`, …) come with it. The server calls no model, so this is cheap enough for every turn.

Team and organisation memory: `client.add(content, visibility="shared")` writes to everyone in the project. Editors' shared writes are active at once; anyone else's wait for an editor's approval.

## Sync any source with dlt

`pip install -e "sdk/python[dlt]"`, then point any dlt source at Agilitas-Mind. Rows with `id`, `title`,
`content`, `url` and `updated_at` become source files that are ingested into the wiki; unchanged rows are skipped,
and rows marked deleted (dlt's `hard_delete` column) are removed with the wiki pages built from them.

```python
import dlt
from llmwiki.dlt import agilitas_mind

@dlt.resource(primary_key="id", write_disposition="merge", columns={"_deleted": {"data_type": "bool", "hard_delete": True}})
def pages():
    yield {"id": "p1", "title": "Expense policy", "content": "Claims within 45 days.", "updated_at": "2026-11-05T00:00:00Z"}
    yield {"id": "p0", "_deleted": True}  # removed upstream

dlt.pipeline("handbook", destination=agilitas_mind(connector="handbook")).run(pages())
```

`mode="messages"` adds chat rows (`thread_id`, `speaker`, `text`, `sent_at`) to memory instead; a deleted message
row forgets the message and the memories drawn from it (`client.forget_messages([...])` does the same directly).

`mode="records"` writes table rows straight into the knowledge graph, with no LLM: each row is an entity, its
columns are facts, and its foreign keys are relations to the rows they point at. With `sql_database(...,
resolve_foreign_keys=True)` the foreign keys come from the database itself:

```python
from dlt.sources.sql_database import sql_database
from llmwiki.dlt import sync_snapshot

sync_snapshot(sql_database("postgresql://.../crm", resolve_foreign_keys=True), connector="crm", mode="records",
              records={"accounts": {"entity_type": "customer"}})
```

In the web app, a "SQL database" connector (Settings → Connectors) does the same on a schedule. The connection
string stays on the connector worker as an environment variable, and `.csv` files added to a project are
imported as records automatically.

Records also answer exact questions that search cannot: `client.record_tables()` lists synced tables, and
`client.query_records("orders", filters=[{"column": "status", "op": "eq", "value": "open"}], group_by="customer_id",
aggregate={"op": "sum", "column": "amount"})` returns exact totals. Chat uses the same queries for "how many" and
"total" questions. Mark columns whose values are things of their own with `records={"customers": {"value_columns":
["country"]}}`, so every customer in Norway links to one "Norway".

For sources that only list what exists now, `sync_snapshot(data, connector=..., pipeline_name=...)` removes
whatever the run did not mention (an empty run is refused unless `allow_empty=True`).

In the web app, Settings → Connectors runs folder and REST API sources on a schedule. Start the worker beside the
server; secrets in a connector's config are written `"env:NAME"` and read from the worker's environment:

```bash
LLM_WIKI_SERVER_URL=http://127.0.0.1:8080 LLM_WIKI_WORKER_TOKEN=... LLM_WIKI_CONNECTOR_ROOTS=/srv/shared \
    python -m llmwiki.connector_worker
```

A complete example
that syncs a folder of notes is in [`examples/dlt_sync_folder.py`](examples/dlt_sync_folder.py); the design is in
[`plans/dlt-integration.md`](../../plans/dlt-integration.md).

## LangChain

```python
from llmwiki.integrations.langchain import langchain_memory_tools, retrieve_context, save_interaction

context = retrieve_context(client, user_input, user_id="asha")
reply = chain.invoke({"context": context, "input": user_input})
save_interaction(client, user_input, reply, user_id="asha")

agent = create_agent(tools=langchain_memory_tools(client, user_id="asha"))
```

The tools are `search_memory`, `save_memory`, `search_sources`, `search_wiki`, and `search_knowledge_graph`. Memory tools are not evidence. Source and graph tools are.

## LangGraph

```python
from llmwiki.integrations.langgraph import langgraph_turn

def chatbot(state):
    return langgraph_turn(client, llm, state, instructions="You are a research assistant.")
```

`llm(system, messages)` returns a string or any object with `content`. State carries `messages` and `user_id` (or `mem0_user_id`), plus optional `agent_id`, `run_id`, and `project_id`.

To run the tutor example:

```bash
pip install -e "sdk/python[langgraph]" langchain-openai
OPENAI_API_KEY=... LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_... \
LLM_WIKI_ORG_PROJECT_ID=prj_... python sdk/python/examples/tutor_agent_langgraph.py --user asha
```

`context_node(agent)` puts the same one-call context in `state["memory"]`.

## CrewAI

```python
from llmwiki.integrations.crewai import crewai_memory_tools, remember_result, user_context

context = user_context(client, "asha", "travel preferences")
# put context in the task description, kick off the crew, then:
remember_result(client, "asha", "Plan a trip to Rome", str(result))
agent.tools = crewai_memory_tools(client, user_id="asha")
```

## OpenAI Agents SDK

```python
from agents import Agent
from llmwiki.integrations.openai_agents import openai_memory_tools

agent = Agent(
    name="Personal assistant",
    instructions="Use search_memory before answering about the user. Use search_sources when a document should be cited.",
    tools=openai_memory_tools(client, user_id="asha", agent_id="assistant"),
)
```

The tools close over the user, agent, and run, so the model cannot pass a different user id.

Or give the agent dynamic instructions that carry the memory context:

```python
from llmwiki.integrations.openai_agents import memory_instructions
agent = Agent(name="Helper", instructions=memory_instructions(client, "You help Asha.", user_id="asha"))
```

## Direct calls

```python
client.add([{"role": "user", "content": "I prefer page numbers."}], user_id="asha")
client.add([{"role": "user", "content": "I moved to Pune."}], user_id="asha", timestamp=1683554160)  # when it was said
client.search("citations", user_id="asha", top_k=5)
client.search("Where did Asha live before?", user_id="asha", include_replaced=True)  # replaced memories too
client.search("trip plans", user_id="asha", max_tokens=500, rerank=True)  # token budget, server reranker
added = client.add([{"role": "user", "content": "I start at Globex on Monday."}], user_id="asha", async_=True)
client.event(added.event_id).status  # PENDING, then SUCCEEDED with results
client.profile(user_id="asha").content  # Markdown profile, rebuilt only when memories change
client.answer("How do they want citations?", user_id="asha")  # needs a chat model on the project
client.search_sources("Nile")
client.search_wiki("Nile")
client.search_graph("Nile")
```

`answer`, and `add` with `infer=True` (the default when you pass messages), need a chat model configured on the project. Search and a literal `add("one statement")` do not.
