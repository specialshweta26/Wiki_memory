import type { GraphSearch, Memory, SourcePassage, WikiHit } from "./types.js"

export const MEMORY_HEADER =
  "User memory — fallible context, not evidence. Follow preferences and corrections. Do not cite these as sources."

export function formatMemoryPrompt(memories: Memory[]): string {
  if (memories.length === 0) return ""
  const lines = [MEMORY_HEADER]
  for (const memory of memories) {
    const kind = memory.kind ? `[${memory.kind}] ` : ""
    lines.push(`- ${kind}${memory.content}`)
  }
  return lines.join("\n")
}

export function formatSources(passages: SourcePassage[]): string {
  if (passages.length === 0) return ""
  const lines = ["Source passages — cite the file path:"]
  for (const passage of passages) {
    const score = typeof passage.score === "number" ? ` | score ${passage.score.toFixed(3)}` : ""
    lines.push(`- ${passage.title} (${passage.path}${score})`)
    if (passage.snippet) lines.push(`  ${passage.snippet}`)
  }
  return lines.join("\n")
}

export function formatWiki(hits: WikiHit[]): string {
  if (hits.length === 0) return ""
  const lines = ["Wiki pages — compiled summaries, not the original documents:"]
  for (const hit of hits) {
    const score = typeof hit.score === "number" ? ` | score ${hit.score.toFixed(3)}` : ""
    lines.push(`- ${hit.title} (${hit.path}${score})`)
    const body = hit.content || hit.snippet
    if (body) lines.push(`  ${body}`)
  }
  return lines.join("\n")
}

export function formatGraph(result: GraphSearch): string {
  if (result.facts.length === 0) return result.note ?? ""
  const who = result.entities.length ? ` — ${result.entities.join(", ")}` : ""
  const lines = [`Knowledge graph facts${who} — cite the source path:`]
  for (const fact of result.facts) {
    const date = fact.date ? ` (${fact.date})` : ""
    const cites = fact.evidence
      .slice(0, 2)
      .filter((ref) => ref.sourcePath || ref.page !== undefined)
      .map((ref) => `${ref.sourcePath}${ref.page !== undefined ? ` p. ${ref.page}` : ""}`)
    const suffix = cites.length ? ` [${cites.join("; ")}]` : ""
    const statement = fact.statement || `${fact.subject} ${fact.predicate} ${fact.object}`.trim()
    lines.push(`- ${statement}${date}${suffix}`)
  }
  return lines.join("\n")
}

export function evidencePrompt(input: { passages: SourcePassage[]; wiki: WikiHit[]; graph: GraphSearch }): string {
  return [formatSources(input.passages), formatWiki(input.wiki), formatGraph(input.graph)].filter(Boolean).join("\n\n")
}
