import type { MemoryClient } from "./client.js"
import { evidencePrompt, formatMemoryPrompt } from "./prompt.js"
import type { ChatTurn, Memory, MemoryEvent, ScopeInput } from "./types.js"

export async function chatTurn(
  client: MemoryClient,
  userInput: string,
  generate: (args: { prompt: string; system: string }) => Promise<string> | string,
  scope: ScopeInput & { capture?: boolean } = {},
): Promise<ChatTurn> {
  const prompt = userInput.trim()
  if (!prompt) throw new Error("userInput is required")
  const memories = await recallMemories(client, prompt, scope)
  const system = formatMemoryPrompt(memories)
  const reply = await generate({ prompt, system })
  let events: MemoryEvent[] = []
  if (scope.capture !== false) {
    const saved = await client.add({
      messages: [
        { role: "user", content: prompt },
        { role: "assistant", content: reply },
      ],
      ...scope,
    })
    events = saved.results
  }
  return { reply, system, memories, events }
}

export const STANDING_KINDS: ReadonlySet<string> = new Set(["preference", "correction", "procedure"])

/**
 * Standing preferences and corrections, then memories related to `query`.
 * A preference such as "answer in three bullets" rarely matches the words of
 * the next question, so search alone drops it.
 */
export async function recallMemories(
  client: MemoryClient,
  query: string,
  scope: ScopeInput & { standingLimit?: number; topK?: number } = {},
): Promise<Memory[]> {
  const { standingLimit = 10, topK, ...rest } = scope
  const standing = (await client.list({ ...rest, limit: 50 })).filter((memory) => STANDING_KINDS.has(memory.kind)).slice(0, standingLimit)
  const related = query.trim() ? (await client.search(query, { ...rest, topK })).memories : []
  const byId = new Map<number, Memory>()
  for (const memory of [...standing, ...related]) if (!byId.has(memory.id)) byId.set(memory.id, memory)
  return [...byId.values()]
}

export async function gatherEvidence(
  client: MemoryClient,
  query: string,
  options: ScopeInput & { topK?: number; maxFacts?: number } = {},
): Promise<string> {
  const [passages, wiki, graph] = await Promise.all([
    client.searchSources(query, options),
    client.searchWiki(query, options),
    client.searchGraph(query, options),
  ])
  return evidencePrompt({ passages, wiki, graph })
}
