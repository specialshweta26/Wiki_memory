import type { MemoryClient } from "./client.js"
import { formatGraph, formatMemoryPrompt, formatSources, formatWiki } from "./prompt.js"
import type { ScopeInput } from "./types.js"

export async function searchMemoryText(client: MemoryClient, query: string, scope: ScopeInput = {}): Promise<string> {
  const found = await client.search(query, scope)
  if (found.memories.length === 0 && found.messages.length === 0) return "No relevant memories found."
  const parts: string[] = []
  const block = formatMemoryPrompt(found.memories)
  if (block) parts.push(block)
  if (found.messages.length > 0) {
    parts.push("Past messages:")
    for (const message of found.messages) parts.push(`- ${message.speaker}: ${message.content}`)
  }
  return parts.join("\n")
}

export async function saveMemoryText(client: MemoryClient, content: string, scope: ScopeInput & { kind?: string } = {}): Promise<string> {
  const saved = await client.add({ content, infer: false, kind: scope.kind, ...scope })
  if (saved.results.length === 0) return "Nothing saved."
  return `Saved: ${saved.results.map((event) => `${event.event} #${event.id} ${event.memory}`).join("; ")}`
}

export async function searchSourcesText(client: MemoryClient, query: string, scope: ScopeInput = {}): Promise<string> {
  const passages = await client.searchSources(query, scope)
  return formatSources(passages) || "No source passages matched."
}

export async function searchWikiText(client: MemoryClient, query: string, scope: ScopeInput = {}): Promise<string> {
  const hits = await client.searchWiki(query, scope)
  return formatWiki(hits) || "No wiki pages matched."
}

export async function searchGraphText(client: MemoryClient, query: string, scope: ScopeInput = {}): Promise<string> {
  const graph = await client.searchGraph(query, scope)
  return formatGraph(graph) || "No knowledge graph facts matched."
}
