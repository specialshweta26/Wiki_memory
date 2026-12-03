# OpenAI Agents SDK

Attach Agilitas-Mind memory to an OpenAI Agent. The tools close over `user_id`, `agent_id`, and `run_id`, so a tool call cannot write another user's memory by passing a different id.

## Overview

1. Build `openai_memory_tools` for one user.
2. Pass them to `Agent`.
3. Tell the agent to search memory before answering about the user, and to search sources when a document should be cited.

## Setup

```bash
pip install -e "sdk/python[openai-agents]"
```

`Runner.run` needs `OPENAI_API_KEY`. The tool bodies talk only to Agilitas-Mind.

## Agent

```python
from agents import Agent, Runner
from llmwiki import MemoryClient
from llmwiki.integrations.openai_agents import openai_memory_tools

client = MemoryClient(project_id="prj_...")
agent = Agent(
    name="Personal assistant",
    instructions=(
        "Use search_memory before answering about the user. "
        "Use save_memory for a durable preference or correction. "
        "Use search_sources when a document should be cited."
    ),
    tools=openai_memory_tools(client, user_id="asha", agent_id="assistant"),
)

result = Runner.run_sync(agent, "Should I stay in an Airbnb?")
print(result.final_output)
```

The tools are `search_memory`, `save_memory`, `search_sources`, `search_wiki`, and `search_knowledge_graph`.

## Call a tool without a model

The Agents SDK invokes a tool through `on_invoke_tool(ctx, json)`. This is the path `Runner` uses. It is how you can test the tool against Agilitas-Mind without an OpenAI call.

```python
import asyncio
import json
from agents.tool_context import ToolContext

tools = {tool.name: tool for tool in openai_memory_tools(client, user_id="asha", agent_id="assistant")}

async def call(name: str, payload: dict) -> str:
    raw = json.dumps(payload)
    ctx = ToolContext(None, tool_name=name, tool_call_id="call_1", tool_arguments=raw)
    return await tools[name].on_invoke_tool(ctx, raw)

print(asyncio.run(call("search_memory", {"query": "Airbnb beach"})))
print(asyncio.run(call("save_memory", {"content": "I prefer trains to flights."})))
```

## Code execution

```bash
python docs/integrations/execute_guides.py
```

The OpenAI section searches the memories stored earlier in the same run, then saves a new preference through `on_invoke_tool`. See [recorded-run.md](recorded-run.md).
