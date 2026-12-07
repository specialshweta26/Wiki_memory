export interface Memory {
  id: number
  content: string
  kind: string
  origin: string
  userId: string
  agentId: string
  runId: string
  quote: string
  sessionId: string
  confidence: number
  metadata: Record<string, unknown>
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
  /** `active`, or `proposed` while waiting for approval. */
  status?: string
  /** `private` (its user), `shared` (the project), `team` or `org`. */
  visibility?: string
  /** The team a `team` memory belongs to. */
  team?: string
  score?: number
}

/** A core memory block: short text always in the agent's prompt. */
export interface MemoryBlock {
  id: number
  label: string
  value: string
  description: string
  userId: string
  agentId: string
  limit: number
  readOnly: boolean
  version: number
  updatedBy: string
  updatedAt: string
}

/** Whose block: `shared` means everyone in the project (with agentId: that agent's own); editors only. */
export interface BlockScope {
  userId?: string
  agentId?: string
  shared?: boolean
  projectId?: string
}

/** Memory scopes a read takes from; default all. */
export type MemoryScopeName = "user" | "project" | "team" | "org"

export interface Team {
  team: string
  /** The caller's role: `lead`, `member`, or empty when seen as an admin. */
  role: string
  members: number
}

export interface MemoryEvent {
  id: number
  memory: string
  event: string
  previous?: string
}

export interface PastMessage {
  id: number
  sessionId: string
  speaker: string
  content: string
  context: string
  score: number
}

export interface HistoryEntry {
  event: string
  actor: string
  at: string
  oldContent?: string
  newContent?: string
}

export interface MemorySearch {
  projectId: string
  memories: Memory[]
  messages: PastMessage[]
}

export interface AddResult {
  projectId: string
  results: MemoryEvent[]
  /** Set for `async: true` adds: poll `client.event(eventId)`. */
  eventId?: string
  status: string
}

/** How an `async: true` add ended. */
export interface MemoryEventStatus {
  id: string
  status: "PENDING" | "SUCCEEDED" | "FAILED" | string
  results: MemoryEvent[]
  error?: string
  createdAt: string
  finishedAt?: string
}

/** A person's memories folded into one Markdown profile. */
export interface MemoryProfile {
  content: string
  memoryCount: number
  builtAt: string
  cached: boolean
}

export interface MemoryAnswer {
  projectId: string
  answer: string
  queries: string[]
  memories: Memory[]
  messages: PastMessage[]
}

/** What an agent should know before answering (`MemoryClient.context`). */
export interface MemoryContext {
  projectId: string
  /** The block to put in a prompt. */
  context: string
  profile?: string
  facts: { statement: string; date?: string; source?: string; confidence: number }[]
  memories: Memory[]
  messages: PastMessage[]
  passages: { title: string; path: string; text: string }[]
  tokens: number
  tookMs: number
  skipped: string[]
}

export interface EpisodeInput extends ScopeInput {
  /** Text of the event (an email, a ticket, a tool result). */
  content?: string
  /** A JSON record (a CRM update, a webhook payload); flattened to "field: value" lines. */
  data?: Record<string, unknown>
  /** Where it came from, e.g. "Salesforce". */
  source?: string
  infer?: boolean
  sessionId?: string
  timestamp?: number | string
  visibility?: "private" | "shared" | "team" | "org"
  /** With visibility `team`: which team. */
  team?: string
}

export interface ContextInput extends ScopeInput {
  /** Cap on the block, in tokens (default 2,000). */
  maxTokens?: number
  /** Layers: profile, facts, memories, messages, passages (default all but passages). */
  include?: string[]
  limit?: number
  /** Follow knowledge-graph links in memory search (default: the server's). */
  graph?: boolean
  /** Scopes to read: user, project, team, org (default all). */
  scopes?: MemoryScopeName[]
}

export interface SourcePassage {
  title: string
  path: string
  snippet: string
  score?: number
}

export interface WikiHit {
  path: string
  title: string
  snippet: string
  score?: number
  content?: string
}

export interface GraphEvidenceRef {
  sourcePath: string
  page?: number
  quote: string
}

export interface GraphFact {
  subject: string
  predicate: string
  object: string
  statement: string
  date?: string
  confidence: number
  evidence: GraphEvidenceRef[]
}

export interface GraphSearch {
  projectId: string
  entities: string[]
  facts: GraphFact[]
  note?: string
}

export interface ChatTurn {
  reply: string
  system: string
  memories: Memory[]
  events: MemoryEvent[]
}

export interface ChatMessage {
  role: string
  content: string
}

/** CamelCase is the native shape. Snake_case keys match Mem0 examples. */
export interface ScopeInput {
  userId?: string
  user_id?: string
  agentId?: string
  agent_id?: string
  runId?: string
  run_id?: string
  projectId?: string
  project_id?: string
  filters?: {
    userId?: string
    user_id?: string
    agentId?: string
    agent_id?: string
    runId?: string
    run_id?: string
    projectId?: string
    project_id?: string
  }
}

export interface AddInput extends ScopeInput {
  content?: string
  messages?: ChatMessage[]
  infer?: boolean
  /** Also keep the assistant's replies and remember what it recommended or told the person (default false). */
  assistant?: boolean
  kind?: string
  /** "shared": the team's or organisation's memory (an editor approves others' writes). */
  visibility?: "private" | "shared" | "team" | "org"
  /** With visibility `team`: which team. */
  team?: string
  expiresAt?: string
  expires_at?: string
  metadata?: Record<string, unknown>
  sessionId?: string
  session_id?: string
  /** When it was said: unix seconds, an ISO date or time, or "8 May 2023". */
  timestamp?: number | string
  /** Return at once with an event id; extraction runs on the server. */
  async?: boolean
}

export interface SearchInput extends ScopeInput {
  limit?: number
  topK?: number
  top_k?: number
  /** Replaced memories: true = include (ranked lower unless the query asks
   * about the past), false = never, absent = only for questions about the past. */
  includeReplaced?: boolean
  include_replaced?: boolean
  /** Cap on the text returned, in tokens: memories first, then messages. */
  maxTokens?: number
  max_tokens?: number
  /** Reorder memories with the server's reranker, if configured. */
  rerank?: boolean
  /** Scopes to read: user, project, team, org (default all). Team and org
   * memories are the organisation's, merged into the ranking. */
  scopes?: MemoryScopeName[]
}
