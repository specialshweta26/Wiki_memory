import type { AgentMemory } from "../agent.js"
import type { MemoryClient } from "../client.js"
import { saveMemoryText, searchGraphText, searchMemoryText, searchSourcesText } from "../tools.js"
import type { ScopeInput } from "../types.js"

interface MastraToolModule {
  createTool: (spec: Record<string, unknown>) => unknown
}

interface ZodModule {
  z: {
    object: (shape: Record<string, unknown>) => unknown
    string: () => { describe: (text: string) => unknown }
  }
}

/**
 * Mastra tools with the same remember / memorize split as the Mem0 Mastra guide,
 * plus cited source and knowledge-graph search.
 *
 * Requires optional peers `@mastra/core` and `zod`.
 */
export async function createMastraMemoryTools(client: MemoryClient, scope: ScopeInput = {}) {
  const tools = (await importModule("@mastra/core/tools")) as MastraToolModule
  const { z } = (await importModule("zod")) as ZodModule
  const { createTool } = tools

  const remember = createTool({
    id: "llmwiki-remember",
    description: "Recall long-term memories. They are fallible context, not document evidence.",
    inputSchema: z.object({
      question: z.string().describe("What to look up in saved memories."),
    }),
    execute: async ({ question }: { question: string }) => ({
      answer: await searchMemoryText(client, question, scope),
    }),
  })

  const memorize = createTool({
    id: "llmwiki-memorize",
    description: "Save a durable fact, preference, correction, or instruction.",
    inputSchema: z.object({
      statement: z.string().describe("The statement to save."),
    }),
    execute: async ({ statement }: { statement: string }) => ({
      success: true,
      detail: await saveMemoryText(client, statement, scope),
    }),
  })

  const searchSources = createTool({
    id: "llmwiki-search-sources",
    description: "Search original documents and return cited passages.",
    inputSchema: z.object({
      query: z.string().describe("What to find in the source documents."),
    }),
    execute: async ({ query }: { query: string }) => ({
      passages: await searchSourcesText(client, query, scope),
    }),
  })

  const searchKnowledgeGraph = createTool({
    id: "llmwiki-search-knowledge-graph",
    description: "Search typed facts extracted from source documents, with citations.",
    inputSchema: z.object({
      query: z.string().describe("Entities or relationship to look up."),
    }),
    execute: async ({ query }: { query: string }) => ({
      facts: await searchGraphText(client, query, scope),
    }),
  })

  return { remember, memorize, searchSources, searchKnowledgeGraph }
}

interface ZodField {
  describe: (text: string) => ZodField
  optional: () => ZodField
  int?: () => ZodField
}

interface ZodBuilders {
  object: (shape: Record<string, unknown>) => unknown
  string: () => ZodField
  number: () => ZodField
  boolean: () => ZodField
  enum: (values: [string, ...string[]]) => ZodField
}

/**
 * Mastra tools for `AgentMemory`, keyed by tool name: memory search, ask,
 * save, correct, and forget, plus document, knowledge-graph, and wiki search
 * when the agent has organizational knowledge.
 */
export async function createMastraAgentTools(agent: AgentMemory): Promise<Record<string, unknown>> {
  const { createTool } = (await importModule("@mastra/core/tools")) as MastraToolModule
  const { z } = (await importModule("zod")) as { z: ZodBuilders }
  const out: Record<string, unknown> = {}
  for (const spec of agent.tools()) {
    const shape: Record<string, unknown> = {}
    for (const [key, prop] of Object.entries(spec.parameters.properties)) {
      let field: ZodField
      if (prop.enum?.length) field = z.enum(prop.enum as [string, ...string[]])
      else if (prop.type === "integer") field = z.number().int?.() ?? z.number()
      else if (prop.type === "number") field = z.number()
      else if (prop.type === "boolean") field = z.boolean()
      else field = z.string()
      if (prop.description) field = field.describe(prop.description)
      shape[key] = spec.parameters.required.includes(key) ? field : field.optional()
    }
    out[spec.name] = createTool({
      id: `llmwiki-${spec.name.replace(/_/g, "-")}`,
      description: spec.description,
      inputSchema: z.object(shape),
      execute: async (input: Record<string, unknown>) => ({ result: await agent.callTool(spec.name, input) }),
    })
  }
  return out
}

async function importModule(specifier: string): Promise<unknown> {
  try {
    return await import(specifier)
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err)
    throw new Error(`Install ${specifier} to use llmwiki Mastra tools. ${detail}`)
  }
}
