# llm-wiki-client

Full setup, code, and a recorded run for Vercel AI SDK and Mastra: [docs/integrations](../../docs/integrations/README.md).

TypeScript client for the Agilitas-Mind memory API. `chatTurn` is the Mem0-style loop: search memories, call your model, then store the turn. Source passages, wiki pages, and knowledge-graph facts are separate so they can be cited.

```bash
npm install ./sdk/js
```

The desktop app must be running with the local HTTP API enabled, or set `baseUrl` to the hosted origin.

```ts
import { generateText } from "ai"
import { openai } from "@ai-sdk/openai"
import { MemoryClient, chatTurn } from "llm-wiki-client"

const client = new MemoryClient({ projectId: "current" })
// LLM_WIKI_API_TOKEN, LLM_WIKI_API_BASE_URL, LLM_WIKI_API_PREFIX, LLM_WIKI_PROJECT_ID

const { reply, system } = await chatTurn(
  client,
  "How should I cite sources?",
  ({ prompt, system }) =>
    generateText({ model: openai("gpt-5-mini"), system, prompt }).then((result) => result.text),
  { userId: "asha" },
)
```

`system` is empty when nothing relevant is stored. It is fallible context, not a source.

A token starting with `lwk_` calls `/api/v1/agent`. Any other token calls `/api/v1`. A hosted key stores memories for the key owner. `userId` is honored on the desktop and on a self-hosted server.

## Any agent: `AgentMemory`

One object gives an agent both memories: what this user told it (`memory`), and an organization project it may cite (`knowledge`, optional).

```ts
import { AgentMemory, MemoryClient } from "llm-wiki-client"

const agent = new AgentMemory({
  memory: new MemoryClient({ projectId: "prj_personal" }),
  knowledge: new MemoryClient({ projectId: "prj_company_docs" }),
  userId: "asha",
  agentId: "support-bot",
  knowledgeName: "the policy manuals",
})

const system = `${agent.instructions()}\n\n${await agent.recallPrompt(userInput)}`
// OpenAI: tools: agent.openaiFunctions()   Anthropic: tools: agent.anthropicTools()
const output = await agent.callTool(call.name, call.arguments) // raw JSON string is fine
await agent.capture(userInput, reply)
```

The tools are `search_memory`, `ask_memory`, `save_memory`, `correct_memory`, `forget_memory`, and with knowledge `search_sources`, `search_knowledge_graph`, `search_wiki`. Recall always includes standing preferences and corrections. For Mastra, `createMastraAgentTools(agent)` from `llm-wiki-client/mastra` returns the same tools keyed by name.

## Standalone retrieve and add

```ts
import { saveMemoryText, searchMemoryText } from "llm-wiki-client"

const memories = await searchMemoryText(client, "citations", { userId: "asha" })
const saved = await saveMemoryText(client, "Cite page numbers.", { userId: "asha" })
```

Snake_case scope keys (`user_id`, `filters`) are accepted so Mem0 snippets move over with a small edit.

## One call before each turn: `context`

```ts
const found = await client.context("What did we decide about Orion?", { userId: "asha", maxTokens: 1500 })
// found.context: profile, graph facts with sources, memories (with graph hops and team memory), earlier messages
```

### Vercel AI SDK

```ts
import { wrapLanguageModel } from "ai"
import { memoryMiddleware } from "llmwiki"
const model = wrapLanguageModel({ model: openai("gpt-4o"), middleware: memoryMiddleware({ client, userId: "asha" }) })
```

Before each model call, the middleware puts the context for the latest user message in a system message. If the lookup fails, the call goes ahead unchanged.

## Mastra

```ts
import { createMastraMemoryTools } from "llm-wiki-client/mastra"

const tools = await createMastraMemoryTools(client, { userId: "asha" })
// tools.remember, tools.memorize, tools.searchSources, tools.searchKnowledgeGraph
```

This import needs `@mastra/core` and `zod`.

## Direct calls

```ts
await client.add({ messages: [{ role: "user", content: "I prefer page numbers." }], userId: "asha" })
await client.search("citations", { userId: "asha", limit: 5 })
await client.answer("How do they want citations?", { userId: "asha" })
await client.searchSources("Nile")
await client.searchWiki("Nile")
await client.searchGraph("Nile")
```

`answer`, and `add` when `messages` are sent with `infer: true`, need a chat model on the project. Search and `add({ content })` do not.
