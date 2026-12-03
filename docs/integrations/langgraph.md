# LangGraph

Add a memory node to a LangGraph. The node reads the latest user message, recalls Agilitas-Mind memories, calls the graph's model, and returns the assistant message for the graph to append.

## Overview

1. The graph state carries `messages`, `user_id` (or `mem0_user_id`), and optional `agent_id`, `run_id`, and `project_id`.
2. `langgraph_turn` searches, calls `llm(system, messages)`, and stores the turn.
3. The node returns `{messages: [{role, content}]}`.

## Setup

```bash
pip install -e "sdk/python[langgraph]"
```

## The node

`llm` is your graph model. It receives the memory block already joined with `instructions`. Return a string or any object with `content`.

```python
from langgraph.graph import END, START, StateGraph
from llmwiki import MemoryClient
from llmwiki.integrations.langgraph import langgraph_turn

client = MemoryClient(project_id="prj_...")

def llm(system: str, messages: list) -> str:
    response = model.invoke([{"role": "system", "content": system}, *messages])
    return response.content

def chatbot(state: dict) -> dict:
    return langgraph_turn(client, llm, state, instructions="You are a travel planner.")

graph = StateGraph(dict)
graph.add_node("chatbot", chatbot)
graph.add_edge(START, "chatbot")
graph.add_edge("chatbot", END)

result = graph.compile().invoke({
    "messages": [{"role": "user", "content": "Should I stay in an Airbnb?"}],
    "user_id": "asha",
    "agent_id": "travel",
    "project_id": "prj_...",
})
print(result["messages"][0]["content"])
```

`user_id` in the state is the same field Mem0 graphs use as `mem0_user_id`. Either name works.

## Code execution

```bash
python docs/integrations/execute_guides.py
```

The script compiles this graph and invokes it. The model function reads the memory block and answers from it. Output is in [recorded-run.md](recorded-run.md) under `LangGraph`.

## What to expect

The assistant reply mentions the stored preference when search hits. The node also sends the user and assistant messages to `add`, which extracts further memories when the project has a chat model. Use one `agent_id` for the whole graph so a later node sees what an earlier node saved.
