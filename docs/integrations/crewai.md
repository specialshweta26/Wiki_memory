# CrewAI

Give a CrewAI crew the user's memory before the task starts, then store the outcome. Agents that should decide for themselves get tools instead.

## Overview

1. `user_context` builds the memory block for the task description.
2. The crew runs with its own model.
3. `remember_result` stores the request and the crew's answer.
4. `crewai_memory_tools` adds `search_memory`, `save_memory`, `search_sources`, and `search_knowledge_graph` to an agent.

## Setup

```bash
pip install -e "sdk/python[crewai]"
```

Install that extra on Python 3.12. Current CrewAI does not import on Python 3.14.

## Task context

```python
from crewai import Agent, Crew, Task
from llmwiki import MemoryClient
from llmwiki.integrations.crewai import remember_result, user_context

client = MemoryClient(project_id="prj_...")
user_id = "asha"
request = "Plan a weekend that fits how I like to stay."

context = user_context(client, user_id, request, agent_id="travel")
task = Task(
    description=f"{request}\n\n{context}",
    expected_output="A short plan that follows the user's preferences.",
    agent=Agent(role="Planner", goal="Plan the trip", backstory="You use the memory block in the task."),
)
result = Crew(agents=[task.agent], tasks=[task]).kickoff()
remember_result(client, user_id, request, str(result), agent_id="travel")
```

The memory block is fallible context. Put cited source passages in the task only when you also call `search_sources`.

## Tools

```python
from llmwiki.integrations.crewai import crewai_memory_tools

agent.tools = crewai_memory_tools(client, user_id="asha", agent_id="travel")
```

Each tool is a `crewai.tools.BaseTool`. `run` takes the query or the statement.

```python
tools = {tool.name: tool for tool in agent.tools}
print(tools["search_memory"].run("beach Airbnb"))
print(tools["save_memory"].run("I like late breakfasts."))
```

## Code execution

```bash
LLM_WIKI_ONLY=crewai python3.12 docs/integrations/execute_guides.py
```

That command recalls the preferences saved by the other guides, stores one statement through the CrewAI tool, and calls `remember_result`. The transcript is in [recorded-run.md](recorded-run.md) under `CrewAI`.

`kickoff()` needs the crew's own model key. The executed sample calls the memory tools and helpers directly, which is the same code the agent runs when it picks a tool.
