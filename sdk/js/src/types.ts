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
  score?: number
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
}

export interface MemoryAnswer {
  projectId: string
  answer: string
  queries: string[]
  memories: Memory[]
  messages: PastMessage[]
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
  kind?: string
  expiresAt?: string
  expires_at?: string
  metadata?: Record<string, unknown>
  sessionId?: string
  session_id?: string
  /** When it was said: unix seconds, an ISO date or time, or "8 May 2023". */
  timestamp?: number | string
}

export interface SearchInput extends ScopeInput {
  limit?: number
  topK?: number
  top_k?: number
  /** Replaced memories: true = include (ranked lower unless the query asks
   * about the past), false = never, absent = only for questions about the past. */
  includeReplaced?: boolean
  include_replaced?: boolean
}
