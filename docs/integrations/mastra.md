# Mastra

Mastra agents keep Agilitas-Mind memory in tools. `remember` recalls. `memorize` saves one statement. Two more tools search cited sources and the knowledge graph.

## Overview

1. Install the optional peers `@mastra/core` and `zod`.
2. Create the tools for one user, agent, and run.
3. Pass them to a Mastra `Agent`, or call `execute` yourself.

## Setup

```bash
cd sdk/js && npm install && npm run build
npm install ./sdk/js @mastra/core zod
```

`createMastraMemoryTools` loads `@mastra/core/tools` and `zod` when you call it. The client package does not require them until then.

## Tools

Current `@mastra/core` calls `execute` as `(inputData, context)`. The input is the object itself (`{ question }`), matching Mastra's tool guide.

```ts
import { Agent } from "@mastra/core/agent"
import { openai } from "@ai-sdk/openai"
import { MemoryClient } from "llm-wiki-client"
import { createMastraMemoryTools } from "llm-wiki-client/mastra"

const client = new MemoryClient({ projectId: "prj_..." })
const memory = await createMastraMemoryTools(client, {
  userId: "asha",
  agentId: "travel",
  projectId: "prj_...",
})

const agent = new Agent({
  name: "Travel agent",
  instructions: `
    Use remember before answering about the user.
    Use memorize for a durable preference or correction.
    Use searchSources when a document should be cited.
  `,
  model: openai("gpt-5-mini"),
  tools: memory,
})
```

| Tool | Input | Result |
| --- | --- | --- |
| `remember` | `{ question }` | `{ answer }` memory block |
| `memorize` | `{ statement }` | `{ success, detail }` |
| `searchSources` | `{ query }` | `{ passages }` with file paths |
| `searchKnowledgeGraph` | `{ query }` | `{ facts }` with citations |

Calling a tool from a test:

```ts
const remembered = await memory.remember.execute({ question: "beach Airbnb" })
const saved = await memory.memorize.execute({
  statement: "I want a quiet Airbnb near the beach.",
})
```

`memorize` stores the statement as written. It does not wait for the extraction model.

## Code execution

```bash
npm --prefix sdk/js run build
python docs/integrations/execute_guides.py
```

`@mastra/core` and `zod` must be resolvable from `sdk/js` (install them there, or in a project that depends on this package). The Mastra section of [recorded-run.md](recorded-run.md) shows recall of the earlier preferences and the saved statement.
