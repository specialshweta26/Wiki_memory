import { invoke } from "@tauri-apps/api/core"

export const MEMORY_KINDS = ["fact", "preference", "procedure", "project_context", "correction", "event", "commitment"] as const
export type MemoryKind = (typeof MEMORY_KINDS)[number]

/** One thing the assistant remembers (see src-tauri/src/commands/memory.rs). */
export interface AgentMemory {
  id: number
  content: string
  kind: MemoryKind
  origin: "user_stated" | "agent_inferred"
  userId: string
  agentId: string
  runId: string
  quote: string
  sessionId: string
  confidence: number
  createdAt: string
  updatedAt: string
  /** When it was said. */
  observedAt?: string
  /** When it became true. */
  validFrom?: string
  /** Set when replaced: when it stopped being true. */
  validTo?: string
  expiresAt?: string
  replacedBy?: number
  lastAccessedAt?: string
  accessCount?: number
  /** Who and what it is about (lowercased names). */
  entities?: string[]
  /** `active`, or `proposed` while waiting for approval in Review. */
  status?: "active" | "proposed"
  metadata?: Record<string, unknown>
}

/** A person's memories folded into one Markdown profile. */
export interface MemoryProfile {
  content: string
  memoryCount: number
  builtAt: string
  cached: boolean
}

export interface MemoryHistoryEntry {
  event: "ADD" | "CONFIRM" | "UPDATE" | "REPLACE" | "DELETE" | "PROPOSE" | "APPROVE"
  oldContent?: string
  newContent?: string
  actor: string
  at: string
}

export const listMemories = (projectPath: string, includeReplaced = false) =>
  invoke<AgentMemory[]>("memory_list", { projectPath, includeReplaced })

export const addMemory = (projectPath: string, content: string, kind?: AgentMemory["kind"]) =>
  invoke<{ id: number; event: string }>("memory_add", { projectPath, content, kind: kind ?? null })

export const updateMemory = (projectPath: string, id: number, content: string) =>
  invoke<AgentMemory>("memory_update", { projectPath, id, content })

export const deleteMemory = (projectPath: string, id: number) => invoke<boolean>("memory_delete", { projectPath, id })

export const deleteAllMemories = (projectPath: string) => invoke<number>("memory_delete_all", { projectPath })

export const memoryHistory = (projectPath: string, id: number) =>
  invoke<MemoryHistoryEntry[]>("memory_history_cmd", { projectPath, id })

/** Memories waiting for approval (inferred, when approval is required). */
/** What the knowledge graph learned from the person's conversations. */
export interface ConversationGraph {
  nodes: Array<{ id: number; name: string; entityType: string; description: string; memories: number; facts: number }>
  facts: Array<{
    id: number
    source: number
    target?: number | null
    value?: string | null
    predicate: string
    statement: string
    date?: string | null
    sessionIds: string[]
    quote: string
  }>
  memories: Array<{ id: number; content: string; kind: string; sessionId: string; entityIds: number[] }>
  truncated: boolean
}

export const conversationGraph = (projectPath: string) => invoke<ConversationGraph>("memory_conversation_graph", { projectPath })

export const listProposals = (projectPath: string) => invoke<AgentMemory[]>("memory_proposals", { projectPath })

/** Approve a proposal, optionally with edited text; it becomes active. */
export const approveMemory = (projectPath: string, id: number, content?: string) =>
  invoke<AgentMemory>("memory_approve", { projectPath, id, content: content ?? null })

/** Reject a proposal: it is deleted. */
export const rejectMemory = (projectPath: string, id: number) => invoke<boolean>("memory_reject", { projectPath, id })

/** The memories folded into one profile; rebuilt only when they changed. */
export const memoryProfile = (projectPath: string, refresh = false) =>
  invoke<MemoryProfile>("memory_profile", { projectPath, refresh })

/** Everything remembered, as a JSON file the person keeps. */
export function exportMemoriesJson(memories: AgentMemory[]): string {
  return JSON.stringify({ exportedAt: new Date().toISOString(), count: memories.length, memories }, null, 2)
}

/** Start a browser download of `text` (works in the web app and the desktop webview). */
export function downloadText(fileName: string, text: string, type = "application/json"): void {
  const url = URL.createObjectURL(new Blob([text], { type }))
  const link = document.createElement("a")
  link.href = url
  link.download = fileName
  document.body.appendChild(link)
  link.click()
  link.remove()
  setTimeout(() => URL.revokeObjectURL(url), 1_000)
}

export type OriginFilter = "all" | "user_stated" | "agent_inferred"

/** "2023-05-07T…" → "7 May 2023" in the reader's locale. */
export function memoryDay(iso?: string): string {
  if (!iso) return ""
  const date = new Date(iso)
  if (Number.isNaN(date.getTime())) return iso.slice(0, 10)
  return date.toLocaleDateString(undefined, { day: "numeric", month: "short", year: "numeric" })
}

/** Memories matching the search text (content, names, quote) and filters. */
export function filterMemories(memories: AgentMemory[], query: string, kind: MemoryKind | "all", origin: OriginFilter): AgentMemory[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean)
  return memories.filter((m) => {
    if (kind !== "all" && m.kind !== kind) return false
    if (origin !== "all" && m.origin !== origin) return false
    if (words.length === 0) return true
    const haystack = [m.content, m.quote, ...(m.entities ?? [])].join(" ").toLowerCase()
    return words.every((w) => haystack.includes(w))
  })
}
