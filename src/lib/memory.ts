import { invoke } from "@tauri-apps/api/core"

/** One thing the assistant remembers (see src-tauri/src/commands/memory.rs). */
export interface AgentMemory {
  id: number
  content: string
  kind: "fact" | "preference" | "procedure" | "project_context" | "correction"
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
}

export interface MemoryHistoryEntry {
  event: "ADD" | "CONFIRM" | "UPDATE" | "REPLACE" | "DELETE"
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
