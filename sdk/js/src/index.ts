export { LlmWikiError } from "./errors.js"
export { MemoryClient, DEFAULT_BASE_URL, DESKTOP_PREFIX, SERVER_PREFIX } from "./client.js"
export { formatGraph, formatMemoryPrompt, formatSources, formatWiki, evidencePrompt, MEMORY_HEADER } from "./prompt.js"
export { AgentMemory, MEMORY_KINDS } from "./agent.js"
export type { AgentMemoryOptions, JsonSchema, ToolSpec } from "./agent.js"
export { chatTurn, gatherEvidence, recallMemories, STANDING_KINDS } from "./loop.js"
export { saveMemoryText, searchGraphText, searchMemoryText, searchSourcesText, searchWikiText } from "./tools.js"
export type {
  AddInput,
  AddResult,
  ChatMessage,
  ChatTurn,
  GraphFact,
  GraphSearch,
  HistoryEntry,
  Memory,
  MemoryAnswer,
  MemoryEvent,
  MemoryEventStatus,
  MemoryProfile,
  MemorySearch,
  PastMessage,
  ScopeInput,
  SearchInput,
  SourcePassage,
  WikiHit,
} from "./types.js"
