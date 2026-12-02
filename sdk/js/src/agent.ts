import type { MemoryClient } from "./client.js"
import { LlmWikiError } from "./errors.js"
import { recallMemories } from "./loop.js"
import { formatGraph, formatMemoryPrompt, formatSources, formatWiki } from "./prompt.js"
import type { ChatTurn, Memory, MemoryEvent } from "./types.js"

export const MEMORY_KINDS = ["fact", "preference", "procedure", "project_context", "correction", "event"] as const

export interface JsonSchema {
  type: "object"
  properties: Record<string, { type: string; description?: string; enum?: readonly string[] }>
  required: string[]
}

export interface ToolSpec {
  name: string
  description: string
  parameters: JsonSchema
  run: (args: Record<string, unknown>) => Promise<string>
}

export interface AgentMemoryOptions {
  memory: MemoryClient
  /** Project whose documents, wiki, and knowledge graph the agent may cite. Omit for memory only. */
  knowledge?: MemoryClient
  userId?: string
  agentId?: string
  runId?: string
  knowledgeName?: string
  /** Override tool descriptions by name, e.g. `{ search_sources: "Search the policy manuals." }`. */
  descriptions?: Record<string, string>
  standingLimit?: number
  recallLimit?: number
}

const QUERY: JsonSchema = { type: "object", properties: { query: { type: "string", description: "What to look for." } }, required: ["query"] }
const MEMORY_ID = { type: "integer", description: "The #id from search_memory." }

/**
 * Conversational memory for one user, plus read-only organizational knowledge.
 * `tools()` returns framework-neutral specs; `openaiFunctions()`,
 * `anthropicTools()`, and `callTool()` serve raw model clients.
 */
export class AgentMemory {
  readonly memory: MemoryClient
  readonly knowledge?: MemoryClient
  readonly userId: string
  readonly agentId: string
  readonly runId: string
  readonly knowledgeName: string
  readonly descriptions: Record<string, string>
  readonly standingLimit: number
  readonly recallLimit: number

  constructor(options: AgentMemoryOptions) {
    this.memory = options.memory
    this.knowledge = options.knowledge
    this.userId = options.userId ?? ""
    this.agentId = options.agentId ?? ""
    this.runId = options.runId ?? ""
    this.knowledgeName = options.knowledgeName ?? "the organization's documents"
    this.descriptions = options.descriptions ?? {}
    this.standingLimit = options.standingLimit ?? 10
    this.recallLimit = options.recallLimit ?? 8
  }

  get scope() {
    return { userId: this.userId, agentId: this.agentId, runId: this.runId }
  }

  recall(query = ""): Promise<Memory[]> {
    return recallMemories(this.memory, query, { ...this.scope, standingLimit: this.standingLimit, topK: this.recallLimit })
  }

  async recallPrompt(query = ""): Promise<string> {
    try {
      return formatMemoryPrompt(await this.recall(query))
    } catch (err) {
      if (err instanceof LlmWikiError) return ""
      throw err
    }
  }

  async capture(userInput: string, reply: string, infer = true): Promise<MemoryEvent[]> {
    if (!userInput.trim() || !reply.trim()) return []
    try {
      const saved = await this.memory.add({
        messages: [
          { role: "user", content: userInput.trim() },
          { role: "assistant", content: reply.trim() },
        ],
        infer,
        ...this.scope,
      })
      return saved.results
    } catch (err) {
      if (err instanceof LlmWikiError) return []
      throw err
    }
  }

  instructions(): string {
    const lines = [
      "You have two memories and they are not the same thing.",
      "- What this user told you before (the memory block, and search_memory). Follow their preferences and corrections. Never cite it as a source.",
    ]
    if (this.knowledge) {
      const name = this.knowledgeName.charAt(0).toUpperCase() + this.knowledgeName.slice(1)
      lines.push(
        `- ${name}, reachable through search_sources, search_knowledge_graph, and search_wiki. Facts about the subject must come from those results, cited by file and page when given. If they do not contain the answer, say so.`,
      )
    }
    lines.push(
      "For a question about the user's own past that combines several things or asks when, call ask_memory. " +
        "When the user states a lasting preference, goal, or fact about themselves, call save_memory. " +
        "When they say a remembered thing is wrong, find it with search_memory and call correct_memory; call forget_memory when they ask you to forget it.",
    )
    return lines.join("\n")
  }

  /** Recall, `generate({ prompt, system })`, then capture. For agents without tool calling. */
  async turn(
    userInput: string,
    generate: (args: { prompt: string; system: string }) => Promise<string> | string,
    options: { instructions?: string; capture?: boolean } = {},
  ): Promise<ChatTurn> {
    const prompt = userInput.trim()
    if (!prompt) throw new Error("userInput is required")
    let memories: Memory[] = []
    try {
      memories = await this.recall(prompt)
    } catch (err) {
      if (!(err instanceof LlmWikiError)) throw err
    }
    const system = [options.instructions?.trim(), formatMemoryPrompt(memories)].filter(Boolean).join("\n\n")
    const reply = await generate({ prompt, system })
    const events = options.capture === false ? [] : await this.capture(prompt, reply)
    return { reply, system, memories, events }
  }

  tools(): ToolSpec[] {
    const specs: ToolSpec[] = [
      {
        name: "search_memory",
        description: "Search what this user told you before: preferences, goals, corrections, past conversations. Results show #ids. Fallible context, not evidence.",
        parameters: QUERY,
        run: guard("Memory search failed", async ({ query }) => {
          const found = await this.memory.search(String(query), { ...this.scope, topK: this.recallLimit })
          const lines = [
            ...found.memories.map((m) => `- #${m.id} [${m.kind}] ${m.content}${m.createdAt ? ` (saved ${m.createdAt.slice(0, 10)})` : ""}`),
            ...found.messages.slice(0, 5).map((m) => `- earlier ${m.speaker}: ${m.content}`),
          ]
          return lines.length ? ["Remembered about this user (not evidence):", ...lines].join("\n") : "Nothing remembered about that."
        }),
      },
      {
        name: "ask_memory",
        description:
          "Answer a question from everything this user said across past conversations, with dates. Use for questions that combine several remembered things or ask when something happened.",
        parameters: { type: "object", properties: { question: { type: "string", description: "The question about the user's past." } }, required: ["question"] },
        run: guard("Memory answer failed", async ({ question }) => {
          const result = await this.memory.answer(String(question), this.scope)
          return result.answer.trim() || "The remembered conversations do not say."
        }),
      },
      {
        name: "save_memory",
        description: "Remember one lasting thing about this user, in one sentence.",
        parameters: {
          type: "object",
          properties: {
            content: { type: "string", description: "One sentence to remember." },
            kind: { type: "string", enum: MEMORY_KINDS, description: "preference, fact, correction, procedure, project_context, or event." },
          },
          required: ["content"],
        },
        run: guard("Could not save", async ({ content, kind }) => {
          const chosen = (MEMORY_KINDS as readonly string[]).includes(String(kind)) ? String(kind) : "fact"
          const saved = await this.memory.add({ content: String(content), infer: false, kind: chosen, ...this.scope })
          return saved.results.map((e) => `${e.event} #${e.id}: ${e.memory}`).join("; ") || "Nothing saved."
        }),
      },
      {
        name: "correct_memory",
        description: "Replace a remembered thing that the user says is wrong. Find the #id with search_memory first.",
        parameters: {
          type: "object",
          properties: { memory_id: MEMORY_ID, content: { type: "string", description: "The corrected sentence." } },
          required: ["memory_id", "content"],
        },
        run: guard("Could not correct", async ({ memory_id, content }) => {
          const id = Number(memory_id)
          const problem = await this.owned(id)
          if (problem) return problem
          const updated = await this.memory.update(id, String(content))
          return `Corrected #${updated.id}: ${updated.content}`
        }),
      },
      {
        name: "forget_memory",
        description: "Forget a remembered thing when the user asks. Find the #id with search_memory first.",
        parameters: { type: "object", properties: { memory_id: MEMORY_ID }, required: ["memory_id"] },
        run: guard("Could not forget", async ({ memory_id }) => {
          const id = Number(memory_id)
          const problem = await this.owned(id)
          if (problem) return problem
          await this.memory.delete(id)
          return `Forgot #${id}.`
        }),
      },
    ]
    const knowledge = this.knowledge
    if (knowledge) {
      const name = this.knowledgeName
      specs.push(
        {
          name: "search_sources",
          description: `Search ${name}: original passages with file paths. Use for exact wording and details.`,
          parameters: QUERY,
          run: guard("Source search failed", async ({ query }) => formatSources(await knowledge.searchSources(String(query), { topK: 6 })) || "No source passages matched."),
        },
        {
          name: "search_knowledge_graph",
          description: `Search facts extracted from ${name} about people, organizations, places, events, and terms, each cited to a file and page.`,
          parameters: QUERY,
          run: guard("Graph search failed", async ({ query }) => formatGraph(await knowledge.searchGraph(String(query), { maxFacts: 12 })) || "No knowledge graph facts matched."),
        },
        {
          name: "search_wiki",
          description: `Search the wiki compiled from ${name}: summaries for an overview, not the original text.`,
          parameters: QUERY,
          run: guard("Wiki search failed", async ({ query }) => formatWiki(await knowledge.searchWiki(String(query), { topK: 4 })) || "No wiki pages matched."),
        },
      )
    }
    return specs.map((spec) => ({ ...spec, description: this.descriptions[spec.name] ?? spec.description }))
  }

  /** Chat Completions / Responses `tools` entries. */
  openaiFunctions() {
    return this.tools().map((spec) => ({ type: "function" as const, function: { name: spec.name, description: spec.description, parameters: spec.parameters } }))
  }

  /** Anthropic Messages `tools` entries. */
  anthropicTools() {
    return this.tools().map((spec) => ({ name: spec.name, description: spec.description, input_schema: spec.parameters }))
  }

  /** Run a tool call from any model client; `args` may be the raw JSON string. */
  async callTool(name: string, args: string | Record<string, unknown> = {}): Promise<string> {
    const spec = this.tools().find((tool) => tool.name === name)
    if (!spec) return `Unknown tool: ${name}`
    let parsed: Record<string, unknown>
    try {
      parsed = typeof args === "string" ? (JSON.parse(args || "{}") as Record<string, unknown>) : args
    } catch {
      return `${name}: arguments are not valid JSON`
    }
    const missing = spec.parameters.required.filter((key) => parsed[key] === undefined || parsed[key] === null || parsed[key] === "")
    if (missing.length) return `${name}: missing ${missing.join(", ")}`
    return spec.run(parsed)
  }

  /** Refuse ids outside this user and agent, so a model cannot edit someone else's memory by guessing. */
  private async owned(id: number): Promise<string> {
    const refused = `No memory #${id} for this user.`
    if (!Number.isInteger(id)) return refused
    let memory: Memory
    try {
      memory = await this.memory.get(id)
    } catch {
      return refused
    }
    // The server pins userId to the key owner on hosted keys and already refuses other users' ids.
    if (!this.memory.hosted && this.userId && memory.userId && memory.userId !== this.userId) return refused
    if (this.agentId && memory.agentId && memory.agentId !== this.agentId) return refused
    return ""
  }
}

function guard(label: string, body: (args: Record<string, unknown>) => Promise<string>) {
  return async (args: Record<string, unknown>): Promise<string> => {
    try {
      return await body(args)
    } catch (err) {
      if (err instanceof LlmWikiError || err instanceof Error) return `${label}: ${err.message}`
      return `${label}: ${String(err)}`
    }
  }
}
