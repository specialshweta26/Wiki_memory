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

async function importModule(specifier: string): Promise<unknown> {
  try {
    return await import(specifier)
  } catch (err) {
    const detail = err instanceof Error ? err.message : String(err)
    throw new Error(`Install ${specifier} to use llmwiki Mastra tools. ${detail}`)
  }
}
