# Recorded run

This is the output of `docs/integrations/execute_guides.py` and `execute_node.mjs` against the local web app `http://127.0.0.1:8080` (`llm-wiki-server` 0.6.13, project Meera notes). The model function in each guide is local. The memory, tool, and search calls are the real API.

Python 3.14 ran LangChain, LangGraph, OpenAI Agents, MCP, and `chat_turn`, then Node ran the Vercel and Mastra guides. CrewAI ran with Python 3.12, because that package does not import on 3.14. The script then deleted the memories it created (`2383`–`2388`) and the conversation rows for agent `docs-guide`.

```
== LangChain
Saved: ADD #2383 I am more of a beach person than a mountain person.
Saved: ADD #2384 I like Airbnb more.
User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources.
- [fact] I am more of a beach person than a mountain person.
- [fact] I like Airbnb more.
reply: Book an Airbnb by the beach.
save_interaction events: []

== LangGraph
assistant: Book an Airbnb by the beach.

== OpenAI Agents SDK
User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources.
- [fact] I am more of a beach person than a mountain person.
- [fact] I like Airbnb more.
Past messages:
- user: Should I stay in an Airbnb?
Saved: ADD #2385 I prefer trains to flights.

== MCP llm_wiki_memory
add [('ADD', 2386, 'I want aisle seats.')]
- [fact] I want aisle seats.
- [fact] I prefer trains to flights.

== Python chat_turn
User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources.
- [fact] I am more of a beach person than a mountain person.
- [fact] I like Airbnb more.
- [fact] I want aisle seats.
reply: Book an Airbnb by the beach.
events: []

== Vercel AI SDK
User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources.
- [fact] I am more of a beach person than a mountain person.
- [fact] I like Airbnb more.
- [fact] I want aisle seats.
reply: Book an Airbnb by the beach.
events: (none)

== Mastra
User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources.
- [fact] I am more of a beach person than a mountain person.
- [fact] I like Airbnb more.
Past messages:
- user: Should I book an Airbnb by the beach?
- user: Should I stay in an Airbnb?
Saved: ADD #2387 I want a quiet Airbnb near the beach.
- [fact] I want a quiet Airbnb near the beach.

== CrewAI
User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources.
- [fact] I am more of a beach person than a mountain person.
- [fact] I like Airbnb more.
Past messages:
- user: Should I book an Airbnb by the beach?
- user: Should I stay in an Airbnb?
Saved: ADD #2388 I like late breakfasts.
remember_result events: []
```

`save_interaction`, `chat_turn`, and `remember_result` returned no new memory events because those preferences were already stored as statements. They still wrote the conversation messages, which search then showed under `Past messages`.
