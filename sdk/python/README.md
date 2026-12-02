# llmwiki

Python client for the LLM Wiki memory API. It follows the same loop as the Mem0 framework guides: search before the model runs, then add the turn. Wiki search, source passages, and the knowledge graph are separate calls so document evidence stays citable.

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

## Direct calls

```python
client.add([{"role": "user", "content": "I prefer page numbers."}], user_id="asha")
client.search("citations", user_id="asha", top_k=5)
client.answer("How do they want citations?", user_id="asha")  # needs a chat model on the project
client.search_sources("Nile")
client.search_wiki("Nile")
client.search_graph("Nile")
```

`answer`, and `add` with `infer=True` (the default when you pass messages), need a chat model configured on the project. Search and a literal `add("one statement")` do not.
