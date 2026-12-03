# LangChain

Build a travel agent with LangChain for the conversation and Agilitas-Mind for memory. The chain reads what this user already said, answers, then stores the turn. The same client can hand the model tools when the agent should decide when to look something up.

## Overview

1. Save a preference with a LangChain tool.
2. Retrieve that memory and pass it to the model as context.
3. Store the user message and the assistant reply.
4. Search original documents on a different tool when the answer needs a citation.

## Setup

```bash
pip install -e "sdk/python[langchain]"
```

`langchain-core` is the only extra package. The tool factory imports it when you call `langchain_memory_tools`.

## Retrieve, answer, store

`retrieve_context` returns the memory block. It is empty when nothing relevant is stored. `save_interaction` sends both turns and lets the project model extract memories (`infer` defaults to true for messages).

```python
from llmwiki import MemoryClient
from llmwiki.integrations.langchain import retrieve_context, save_interaction

client = MemoryClient(project_id="prj_...")
user_id = "asha"

def generate(user_input: str, context: str) -> str:
    # context is fallible. Put it in the system message of your ChatModel.
    return chain.invoke({"context": context, "input": user_input}).content

user_input = "Should I stay in an Airbnb?"
context = retrieve_context(client, user_input, user_id=user_id)
reply = generate(user_input, context)
save_interaction(client, user_input, reply, user_id=user_id)
```

## Tools

`langchain_memory_tools` returns five tools bound to one user, agent, and run. The model cannot pass a different user id.

| Tool | What it returns |
| --- | --- |
| `search_memory` | Preferences and facts. Fallible context. |
| `save_memory` | Stores one statement as written. |
| `search_sources` | Passages from original files, with a path. |
| `search_wiki` | Compiled wiki summaries. |
| `search_knowledge_graph` | Typed facts with a file and page. |

```python
from llmwiki.integrations.langchain import langchain_memory_tools

tools = langchain_memory_tools(client, user_id="asha", agent_id="travel")
agent = create_agent(model, tools=tools)
```

Calling a tool from your own code:

```python
by_name = {tool.name: tool for tool in tools}
print(by_name["save_memory"].invoke({"content": "I like Airbnb more."}))
print(by_name["search_memory"].invoke({"query": "beach Airbnb"}))
```

## Code execution

`docs/integrations/execute_guides.py` runs this page against the server. The model function is local so the run does not need an OpenAI key. The memory calls are the real API.

```bash
python docs/integrations/execute_guides.py
```

The LangChain section of the latest run is in [recorded-run.md](recorded-run.md).

## What to expect

`save_memory` prints `Saved: ADD #<id> ...`. `retrieve_context` then includes those lines under the memory header. `save_interaction` returns memory events when the project model extracts something new, and it always stores the conversation messages.

On a hosted `lwk_` key the server stores the memory for the key owner. Pass the same `agent_id` on later searches when you want this agent's memories only.
