import type { MemoryClient } from "./client.js"
import { evidencePrompt, formatMemoryPrompt } from "./prompt.js"
import type { ChatTurn, MemoryEvent, ScopeInput } from "./types.js"

export async function chatTurn(
  client: MemoryClient,
  userInput: string,
  generate: (args: { prompt: string; system: string }) => Promise<string> | string,
  scope: ScopeInput & { capture?: boolean } = {},
): Promise<ChatTurn> {
  const prompt = userInput.trim()
  if (!prompt) throw new Error("userInput is required")
  const found = await client.search(prompt, scope)
  const system = formatMemoryPrompt(found.memories)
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
  return { reply, system, memories: found.memories, events }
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
