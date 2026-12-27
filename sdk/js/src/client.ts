import { LlmWikiError } from "./errors.js"
import type {
  AddInput,
  AddResult,
  ChatMessage,
  GraphFact,
  GraphSearch,
  HistoryEntry,
  Memory,
  ContextInput,
  EpisodeInput,
  MemoryAnswer,
  MemoryContext,
  MemoryEvent,
  MemoryEventStatus,
  MemoryProfile,
  MemorySearch,
  MemoryScopeName,
  MemoryBlock,
  BlockScope,
  PastMessage,
  ScopeInput,
  SearchInput,
  SourcePassage,
  Team,
  WikiHit,
} from "./types.js"

export const DEFAULT_BASE_URL = "http://127.0.0.1:19828"
export const DESKTOP_PREFIX = "/api/v1"
export const SERVER_PREFIX = "/api/v1/agent"

export interface MemoryClientOptions {
  apiKey?: string
  baseUrl?: string
  projectId?: string
  prefix?: string
  fetch?: typeof fetch
}

interface ResolvedScope {
  projectId: string
  userId?: string
  agentId?: string
  runId?: string
}

export class MemoryClient {
  readonly baseUrl: string
  readonly apiKey: string
  readonly prefix: string
  readonly projectId: string
  private readonly fetchImpl: typeof fetch

  constructor(options: MemoryClientOptions = {}) {
    const token = first(options.apiKey, readEnv("LLM_WIKI_API_TOKEN")) ?? ""
    this.apiKey = token.trim()
    const split = splitBase(first(options.baseUrl, readEnv("LLM_WIKI_API_BASE_URL"), DEFAULT_BASE_URL) ?? DEFAULT_BASE_URL)
    this.baseUrl = split.baseUrl
    const forced = first(options.prefix, readEnv("LLM_WIKI_API_PREFIX"))
    if (forced?.trim()) this.prefix = `/${forced.trim().replace(/^\/+|\/+$/g, "")}`
    else if (split.suffix) this.prefix = split.suffix
    else if (this.apiKey.startsWith("lwk_")) this.prefix = SERVER_PREFIX
    else this.prefix = DESKTOP_PREFIX
    this.projectId = (first(options.projectId, readEnv("LLM_WIKI_PROJECT_ID"), "current") ?? "current").trim() || "current"
    this.fetchImpl = options.fetch ?? fetch
  }

  get hosted(): boolean {
    return this.prefix === SERVER_PREFIX
  }

  async add(input: AddInput | string | ChatMessage[] = {}): Promise<AddResult> {
    const options: AddInput = typeof input === "string" ? { content: input } : Array.isArray(input) ? { messages: input } : input
    const scope = resolveScope(options, this.projectId)
    const content = options.content?.trim() ?? ""
    const messages = normalizeMessages(options.messages)
    if (!content && messages.length === 0) throw new Error("add requires content or messages")
    const body: Record<string, unknown> = { ...scopeBody(scope) }
    if (content) body.content = content
    if (messages.length > 0) {
      body.messages = messages
      body.infer = options.infer ?? true
    }
    if (options.kind) body.kind = options.kind
    const expiresAt = options.expiresAt ?? options.expires_at
    if (expiresAt) body.expiresAt = expiresAt
    if (options.visibility) body.visibility = options.visibility
    if (options.team) body.team = options.team
    if (options.metadata) body.metadata = options.metadata
    const sessionId = options.sessionId ?? options.session_id
    if (sessionId) body.sessionId = sessionId
    if (options.timestamp !== undefined && String(options.timestamp).trim()) body.timestamp = options.timestamp
    if (options.async) body.async = true
    const payload = await this.request("POST", projectPath(scope.projectId, "/memories"), { body })
    return {
      projectId: text(payload, "projectId"),
      results: events(payload.results),
      eventId: optionalText(payload, "eventId"),
      status: text(payload, "status") || "SUCCEEDED",
    }
  }

  /** Store a raw event (text or a JSON record) and extract memories from it. */
  async addEpisode(input: EpisodeInput): Promise<AddResult> {
    if ((input.content === undefined) === (input.data === undefined)) throw new Error("addEpisode takes content or data, not both")
    const scope = resolveScope(input, this.projectId)
    const body: Record<string, unknown> = { ...scopeBody(scope) }
    if (input.data !== undefined) Object.assign(body, { type: "json", data: input.data })
    else Object.assign(body, { type: "text", content: input.content })
    for (const key of ["source", "infer", "sessionId", "timestamp", "visibility"] as const) {
      const value = input[key]
      if (value !== undefined && String(value).trim()) body[key] = value
    }
    const payload = await this.request("POST", projectPath(scope.projectId, "/episodes"), { body })
    return { projectId: text(payload, "projectId"), results: events(payload.results), eventId: undefined, status: text(payload, "status") || "SUCCEEDED" }
  }

  /** How an `async: true` add ended: PENDING, SUCCEEDED (with results) or FAILED. */
  async event(eventId: string, options: ScopeInput = {}): Promise<MemoryEventStatus> {
    const scope = resolveScope(options, this.projectId)
    const payload = await this.request("GET", projectPath(scope.projectId, `/memories/events/${encodeURIComponent(eventId)}`))
    if (!isRecord(payload.event)) throw new LlmWikiError("memory event response is missing event")
    const event = payload.event
    return {
      id: text(event, "id"),
      status: text(event, "status"),
      results: Array.isArray(event.results) ? events(event.results) : [],
      error: optionalText(event, "error"),
      createdAt: text(event, "createdAt"),
      finishedAt: optionalText(event, "finishedAt"),
    }
  }

  /** The scope's current memories folded into one profile; rebuilt only when they changed. */
  async profile(options: ScopeInput & { refresh?: boolean } = {}): Promise<MemoryProfile> {
    const scope = resolveScope(options, this.projectId)
    const params = new URLSearchParams()
    for (const [key, value] of Object.entries(scopeBody(scope))) params.set(key, value)
    if (options.refresh) params.set("refresh", "true")
    const query = params.toString()
    const payload = await this.request("GET", `${projectPath(scope.projectId, "/memories/profile")}${query ? `?${query}` : ""}`)
    if (!isRecord(payload.profile)) throw new LlmWikiError("memory profile response is missing profile")
    const profile = payload.profile
    return {
      content: text(profile, "content"),
      memoryCount: typeof profile.memoryCount === "number" ? profile.memoryCount : 0,
      builtAt: text(profile, "builtAt"),
      cached: profile.cached === true,
    }
  }

  async search(query: string, options: SearchInput = {}): Promise<MemorySearch> {
    const trimmed = query.trim()
    if (!trimmed) throw new Error("query is required")
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { query: trimmed, ...scopeBody(scope) }
    const limit = options.limit ?? options.topK ?? options.top_k
    if (limit !== undefined) body.limit = limit
    const includeReplaced = options.includeReplaced ?? options.include_replaced
    if (includeReplaced !== undefined) body.includeReplaced = includeReplaced
    const maxTokens = options.maxTokens ?? options.max_tokens
    if (maxTokens !== undefined) body.maxTokens = maxTokens
    if (options.rerank !== undefined) body.rerank = options.rerank
    if (options.scopes !== undefined) body.scopes = options.scopes
    const payload = await this.request("POST", projectPath(scope.projectId, "/memories/search"), { body })
    return {
      projectId: text(payload, "projectId"),
      memories: memories(payload.memories),
      messages: pastMessages(payload.messages),
    }
  }

  async answer(question: string, options: SearchInput & { plan?: boolean } = {}): Promise<MemoryAnswer> {
    const trimmed = question.trim()
    if (!trimmed) throw new Error("question is required")
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { question: trimmed, ...scopeBody(scope) }
    if (options.limit !== undefined) body.limit = options.limit
    if (options.plan !== undefined) body.plan = options.plan
    if (options.scopes !== undefined) body.scopes = options.scopes
    const payload = await this.request("POST", projectPath(scope.projectId, "/memories/answer"), { body })
    const result = record(payload.result, "memory answer result")
    const queries = Array.isArray(result.queries) ? result.queries.filter((item): item is string => typeof item === "string") : []
    return {
      projectId: text(payload, "projectId"),
      answer: text(result, "answer"),
      queries,
      memories: memories(result.memories),
      messages: pastMessages(result.messages),
    }
  }

  /**
   * What an agent should know before answering, as one prompt block: the
   * cached profile, knowledge-graph facts with sources, memories (with graph
   * hops) and earlier messages; document passages when included. No model
   * call on the server, so it can run on every turn.
   */
  async context(query: string, options: ContextInput = {}): Promise<MemoryContext> {
    const trimmed = query.trim()
    if (!trimmed) throw new Error("query is required")
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { query: trimmed, ...scopeBody(scope) }
    if (options.maxTokens !== undefined) body.maxTokens = options.maxTokens
    if (options.include !== undefined) body.include = options.include
    if (options.limit !== undefined) body.limit = options.limit
    if (options.graph !== undefined) body.graph = options.graph
    if (options.scopes !== undefined) body.scopes = options.scopes
    const payload = await this.request("POST", projectPath(scope.projectId, "/context"), { body })
    const result = record(payload.result, "context result")
    const list = (value: unknown) => (Array.isArray(value) ? value.filter(isRecord) : [])
    return {
      projectId: text(payload, "projectId"),
      context: text(result, "context"),
      profile: optionalText(result, "profile"),
      facts: list(result.facts).map((f) => ({
        statement: text(f, "statement"),
        date: optionalText(f, "date"),
        source: optionalText(f, "source"),
        confidence: typeof f.confidence === "number" ? f.confidence : 0,
      })),
      memories: memories(result.memories),
      messages: pastMessages(result.messages),
      passages: list(result.passages).map((p) => ({ title: text(p, "title"), path: text(p, "path"), text: text(p, "text") })),
      tokens: typeof result.tokens === "number" ? result.tokens : 0,
      tookMs: typeof result.tookMs === "number" ? result.tookMs : 0,
      skipped: Array.isArray(result.skipped) ? result.skipped.filter((x): x is string => typeof x === "string") : [],
    }
  }

  /** Link memories written before graph links existed to their graph entities. */
  // ── Core memory blocks ─────────────────────────────────────────────

  /** Every block that applies to this user and agent (`context` puts them first). */
  async blocks(options: BlockScope = {}): Promise<MemoryBlock[]> {
    const raw = (await this.request("GET", `${this.blockPath(options)}${orgQuery({ userId: options.userId, agentId: options.agentId })}`)).blocks
    return Array.isArray(raw) ? (raw.filter(isRecord) as unknown as MemoryBlock[]) : []
  }

  async block(label: string, options: BlockScope = {}): Promise<MemoryBlock> {
    return record((await this.request("GET", `${this.blockPath(options, label)}${blockQuery(options)}`)).block, "block") as unknown as MemoryBlock
  }

  /** Write a block whole; over its limit is an error, and `expectedVersion` refuses a stale write. */
  async setBlock(
    label: string,
    value: string,
    options: BlockScope & { description?: string; limit?: number; readOnly?: boolean; expectedVersion?: number } = {},
  ): Promise<MemoryBlock> {
    const { projectId: _p, ...rest } = options
    const body: Record<string, unknown> = { value, ...rest }
    return record((await this.request("POST", this.blockPath(options, label), { body })).block, "block") as unknown as MemoryBlock
  }

  async appendBlock(label: string, text: string, options: BlockScope = {}): Promise<MemoryBlock> {
    const { projectId: _p, ...rest } = options
    return record((await this.request("POST", `${this.blockPath(options, label)}/append`, { body: { text, ...rest } })).block, "block") as unknown as MemoryBlock
  }

  /** Swap one exact passage (it must occur once); an empty `next` deletes it. */
  async replaceBlock(label: string, old: string, next: string, options: BlockScope = {}): Promise<MemoryBlock> {
    const { projectId: _p, ...rest } = options
    const body = { old, new: next, ...rest }
    return record((await this.request("POST", `${this.blockPath(options, label)}/replace`, { body })).block, "block") as unknown as MemoryBlock
  }

  async deleteBlock(label: string, options: BlockScope = {}): Promise<boolean> {
    return Boolean((await this.request("DELETE", `${this.blockPath(options, label)}${blockQuery(options)}`)).removed)
  }

  private blockPath(options: BlockScope, label?: string): string {
    const scope = resolveScope({ projectId: options.projectId }, this.projectId)
    return projectPath(scope.projectId, `/memories/blocks${label === undefined ? "" : `/${encodeURIComponent(label)}`}`)
  }

  // ── Organisation and team memory ────────────────────────────────────

  /** Make a project memory the team's (`visibility: "team"`, `team`) or the
   * organisation's (`"org"`). Active at once for team members and org admins
   * (the original then closes); otherwise it waits for an admin. */
  async promote(memoryId: number, options: ScopeInput & { visibility: "team" | "org"; team?: string }): Promise<Memory> {
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { visibility: options.visibility, ...scopeBody(scope) }
    if (options.team) body.team = options.team
    const payload = await this.request("POST", projectPath(scope.projectId, `/memories/${memoryId}/promote`), { body })
    return parseMemory(record(payload.memory, "promoted memory"))
  }

  /** Write one team or organisation memory; event `PROPOSE` means it waits for an admin. */
  async orgAdd(content: string, options: { visibility?: "team" | "org"; team?: string; userId?: string; kind?: string } = {}): Promise<MemoryEvent> {
    const trimmed = content.trim()
    if (!trimmed) throw new Error("content is required")
    const body: Record<string, unknown> = { content: trimmed, visibility: options.visibility ?? "org" }
    for (const key of ["team", "userId", "kind"] as const) if (options[key]) body[key] = options[key]
    const results = events((await this.request("POST", "/org/memories", { body })).results)
    if (results.length === 0) throw new LlmWikiError("org memory add response is missing results")
    return results[0]
  }

  /** Search only the organisation's and the caller's teams' memories. */
  async orgSearch(query: string, options: { userId?: string; limit?: number; scopes?: MemoryScopeName[] } = {}): Promise<Memory[]> {
    const body: Record<string, unknown> = { query: query.trim(), ...options }
    return memories((await this.request("POST", "/org/memories/search", { body })).memories)
  }

  /** Organisation memories; `status: "proposed"` lists what waits for an admin. */
  async orgMemories(options: { status?: string; visibility?: "team" | "org"; team?: string; userId?: string; limit?: number } = {}): Promise<Memory[]> {
    return memories((await this.request("GET", `/org/memories${orgQuery(options)}`)).memories)
  }

  async orgApprove(memoryId: number, options: { content?: string; userId?: string } = {}): Promise<Memory> {
    return parseMemory(record((await this.request("POST", `/org/memories/${memoryId}/approve`, { body: { ...options } })).memory, "approved memory"))
  }

  async orgReject(memoryId: number, options: { userId?: string } = {}): Promise<boolean> {
    return Boolean((await this.request("POST", `/org/memories/${memoryId}/reject`, { body: { ...options } })).removed)
  }

  async orgDelete(memoryId: number, options: { userId?: string } = {}): Promise<boolean> {
    return Boolean((await this.request("DELETE", `/org/memories/${memoryId}${orgQuery(options)}`)).removed)
  }

  /** Erase a person from the organisation's memory and its teams. */
  async orgForgetUser(userId: string): Promise<number> {
    const payload = await this.request("DELETE", `/org/memories${orgQuery({ userId })}`)
    return typeof payload.deleted === "number" ? payload.deleted : 0
  }

  async teams(options: { userId?: string } = {}): Promise<Team[]> {
    const raw = (await this.request("GET", `/org/teams${orgQuery(options)}`)).teams
    return Array.isArray(raw) ? raw.filter(isRecord).map((t) => ({ team: text(t, "team"), role: text(t, "role"), members: number(t, "members") })) : []
  }

  async teamMembers(team: string, options: { userId?: string } = {}): Promise<{ userId: string; role: string }[]> {
    const raw = (await this.request("GET", `/org/teams/${encodeURIComponent(team)}/members${orgQuery(options)}`)).members
    return Array.isArray(raw) ? raw.filter(isRecord).map((m) => ({ userId: text(m, "userId"), role: text(m, "role") })) : []
  }

  /** Add `memberId` to `team` (org admins, or the team's lead). */
  async addTeamMember(team: string, memberId: string, options: { role?: "member" | "lead"; userId?: string } = {}): Promise<{ userId: string; role: string }> {
    const body: Record<string, unknown> = { memberId, role: options.role ?? "member" }
    if (options.userId) body.userId = options.userId
    const member = record((await this.request("POST", `/org/teams/${encodeURIComponent(team)}/members`, { body })).member, "team member")
    return { userId: text(member, "userId"), role: text(member, "role") }
  }

  async removeTeamMember(team: string, memberId: string, options: { userId?: string } = {}): Promise<boolean> {
    const path = `/org/teams/${encodeURIComponent(team)}/members/${encodeURIComponent(memberId)}${orgQuery(options)}`
    return Boolean((await this.request("DELETE", path)).removed)
  }

  async linkMemories(options: ScopeInput = {}): Promise<number> {
    const scope = resolveScope(options, this.projectId)
    const payload = await this.request("POST", projectPath(scope.projectId, "/memories/link"), { body: {} })
    return typeof payload.linked === "number" ? payload.linked : 0
  }

  async list(options: SearchInput & { includeReplaced?: boolean } = {}): Promise<Memory[]> {
    const scope = resolveScope(options, this.projectId)
    const params = new URLSearchParams()
    for (const [key, value] of Object.entries(scopeBody(scope))) params.set(key, value)
    if (options.limit !== undefined) params.set("limit", String(options.limit))
    if (options.includeReplaced) params.set("includeReplaced", "true")
    const query = params.toString()
    const payload = await this.request("GET", `${projectPath(scope.projectId, "/memories")}${query ? `?${query}` : ""}`)
    return memories(payload.memories)
  }

  /** With a service key, pass `userId`: the call then fails (404) unless the
   * memory is that user's or shared. The same for update, delete and history. */
  async get(memoryId: number, options: ScopeInput = {}): Promise<Memory> {
    const scope = resolveScope(options, this.projectId)
    const payload = await this.request("GET", projectPath(scope.projectId, `/memories/${memoryId}${ownerQuery(scope)}`))
    return parseMemory(record(payload.memory, "memory"))
  }

  async update(memoryId: number, content: string, options: ScopeInput = {}): Promise<Memory> {
    const trimmed = content.trim()
    if (!trimmed) throw new Error("content is required")
    const scope = resolveScope(options, this.projectId)
    const payload = await this.request("PATCH", projectPath(scope.projectId, `/memories/${memoryId}`), { body: { content: trimmed, ...(scope.userId ? { userId: scope.userId } : {}) } })
    return parseMemory(record(payload.memory, "memory"))
  }

  async delete(memoryId: number, options: ScopeInput = {}): Promise<number> {
    const scope = resolveScope(options, this.projectId)
    const payload = await this.request("DELETE", projectPath(scope.projectId, `/memories/${memoryId}${ownerQuery(scope)}`))
    return deletedCount(payload.deleted)
  }

  async deleteAll(options: ScopeInput & { all?: boolean } = {}): Promise<number> {
    const scope = resolveScope(options, this.projectId)
    const params = new URLSearchParams()
    for (const [key, value] of Object.entries(scopeBody(scope))) params.set(key, value)
    if (options.all) params.set("all", "true")
    const query = params.toString()
    const payload = await this.request("DELETE", `${projectPath(scope.projectId, "/memories")}${query ? `?${query}` : ""}`)
    return deletedCount(payload.deleted)
  }

  async history(memoryId: number, options: ScopeInput = {}): Promise<HistoryEntry[]> {
    const scope = resolveScope(options, this.projectId)
    const payload = await this.request("GET", projectPath(scope.projectId, `/memories/${memoryId}/history${ownerQuery(scope)}`))
    if (!Array.isArray(payload.history)) throw new LlmWikiError("memory history response is missing history")
    return payload.history.filter(isRecord).map((item) => ({
      event: text(item, "event"),
      actor: text(item, "actor"),
      at: text(item, "at"),
      oldContent: optionalText(item, "oldContent"),
      newContent: optionalText(item, "newContent"),
    }))
  }

  async searchWiki(query: string, options: ScopeInput & { topK?: number; includeContent?: boolean } = {}): Promise<WikiHit[]> {
    const trimmed = query.trim()
    if (!trimmed) throw new Error("query is required")
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { query: trimmed }
    if (options.topK !== undefined) body.topK = options.topK
    if (options.includeContent !== undefined) body.includeContent = options.includeContent
    const payload = await this.request("POST", projectPath(scope.projectId, "/search"), { body })
    return Array.isArray(payload.results) ? payload.results.filter(isRecord).map(parseWiki) : []
  }

  async searchSources(
    query: string,
    options: ScopeInput & { topK?: number; preferPaths?: string[]; maxChars?: number } = {},
  ): Promise<SourcePassage[]> {
    const trimmed = query.trim()
    if (!trimmed) throw new Error("query is required")
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { query: trimmed }
    if (options.topK !== undefined) body.topK = options.topK
    if (options.preferPaths?.length) body.preferPaths = options.preferPaths
    if (options.maxChars !== undefined) body.maxChars = options.maxChars
    const payload = await this.request("POST", projectPath(scope.projectId, "/sources/search"), { body })
    return Array.isArray(payload.results) ? payload.results.filter(isRecord).map(parsePassage) : []
  }

  async searchGraph(query: string, options: ScopeInput & { maxFacts?: number } = {}): Promise<GraphSearch> {
    const trimmed = query.trim()
    if (!trimmed) throw new Error("query is required")
    const scope = resolveScope(options, this.projectId)
    const body: Record<string, unknown> = { query: trimmed }
    if (options.maxFacts !== undefined) body.maxFacts = options.maxFacts
    const payload = await this.request("POST", projectPath(scope.projectId, "/kg/search"), { body })
    const entities = Array.isArray(payload.entities) ? payload.entities.filter((item): item is string => typeof item === "string") : []
    const facts = Array.isArray(payload.facts) ? payload.facts.filter(isRecord).map(parseFact) : []
    return { projectId: text(payload, "projectId"), entities, facts, note: optionalText(payload, "note") }
  }

  /** Your webhooks: memory changes pushed to your HTTPS endpoint, signed (see verifyWebhook). */
  async webhooks(): Promise<Record<string, unknown>[]> {
    const payload = await this.request("GET", "/webhooks")
    return Array.isArray(payload.webhooks) ? payload.webhooks.filter(isRecord) : []
  }

  /**
   * A new webhook; the answer's `secret` is shown only now. `projectId`: the
   * project (default the client's) or `"org"`; `events`: e.g. `["memory.added"]` (default all).
   */
  async createWebhook(url: string, options: { projectId?: string; events?: string[]; description?: string } = {}): Promise<Record<string, unknown>> {
    const body: Record<string, unknown> = { url, projectId: options.projectId ?? this.projectId ?? "current" }
    if (options.events?.length) body.events = options.events
    if (options.description) body.description = options.description
    return this.request("POST", "/webhooks", { body })
  }

  async deleteWebhook(webhookId: string): Promise<boolean> {
    return Boolean((await this.request("DELETE", `/webhooks/${encodeURIComponent(webhookId)}`)).deleted)
  }

  async testWebhook(webhookId: string): Promise<Record<string, unknown>> {
    return this.request("POST", `/webhooks/${encodeURIComponent(webhookId)}/test`, { body: {} })
  }

  private async request(method: string, path: string, options: { body?: Record<string, unknown> } = {}): Promise<Record<string, unknown>> {
    const headers: Record<string, string> = { Accept: "application/json" }
    if (this.apiKey) headers.Authorization = `Bearer ${this.apiKey}`
    if (options.body !== undefined) headers["Content-Type"] = "application/json"
    const url = `${this.baseUrl}${this.prefix}${path}`
    let response: Response
    try {
      response = await this.fetchImpl(url, {
        method,
        headers,
        body: options.body === undefined ? undefined : JSON.stringify(options.body),
      })
    } catch (err) {
      const where = this.hosted ? `llm-wiki-server at ${this.baseUrl}` : "the desktop app"
      throw new LlmWikiError(`Memoryx API request failed. Is ${where} running? ${err instanceof Error ? err.message : String(err)}`)
    }
    const raw = await response.text()
    let payload: Record<string, unknown>
    try {
      const parsed: unknown = raw ? JSON.parse(raw) : {}
      payload = record(parsed, "Memoryx API response")
    } catch (err) {
      throw new LlmWikiError(
        `Memoryx API returned non-JSON response (${response.status}): ${raw.slice(0, 300)}`,
        response.status,
      )
    }
    if (!response.ok || payload.ok === false) {
      const message = typeof payload.error === "string" && payload.error ? payload.error : `HTTP ${response.status}`
      throw new LlmWikiError(`Memoryx API ${response.status}: ${message}`, response.status)
    }
    return payload
  }
}

export function resolveScope(input: ScopeInput, fallbackProject: string): ResolvedScope {
  const filters = input.filters ?? {}
  return {
    projectId: pick(input.projectId, input.project_id, filters.projectId, filters.project_id) ?? fallbackProject,
    userId: pick(input.userId, input.user_id, filters.userId, filters.user_id),
    agentId: pick(input.agentId, input.agent_id, filters.agentId, filters.agent_id),
    runId: pick(input.runId, input.run_id, filters.runId, filters.run_id),
  }
}

function scopeBody(scope: ResolvedScope): Record<string, string> {
  const body: Record<string, string> = {}
  if (scope.userId) body.userId = scope.userId
  if (scope.agentId) body.agentId = scope.agentId
  if (scope.runId) body.runId = scope.runId
  return body
}

/** `?userId=` for calls on one memory; the server checks it is theirs. */
function ownerQuery(scope: ResolvedScope): string {
  return scope.userId ? `?${new URLSearchParams({ userId: scope.userId })}` : ""
}

function projectPath(projectId: string, suffix: string): string {
  return `/projects/${encodeURIComponent(projectId)}${suffix}`
}

function normalizeMessages(messages: ChatMessage[] | undefined): ChatMessage[] {
  if (!messages?.length) return []
  return messages.map((message) => {
    if (!message.role?.trim() || !message.content?.trim()) throw new Error("each message needs a role and content")
    return { role: message.role.trim(), content: message.content.trim() }
  })
}

function blockQuery(options: BlockScope): string {
  return orgQuery({ userId: options.userId, agentId: options.agentId, shared: options.shared ? "true" : undefined })
}

/** `?key=value&…` from the set options, or "". */
function orgQuery(options: Record<string, string | number | undefined>): string {
  const query = new URLSearchParams()
  for (const [key, value] of Object.entries(options)) if (value !== undefined && String(value) !== "") query.set(key, String(value))
  const encoded = query.toString()
  return encoded ? `?${encoded}` : ""
}

function parseMemory(data: Record<string, unknown>): Memory {
  const metadata = isRecord(data.metadata) ? data.metadata : {}
  return {
    id: number(data, "id"),
    content: text(data, "content"),
    kind: text(data, "kind") || "fact",
    origin: text(data, "origin"),
    userId: text(data, "userId"),
    agentId: text(data, "agentId"),
    runId: text(data, "runId"),
    quote: text(data, "quote"),
    sessionId: text(data, "sessionId"),
    confidence: typeof data.confidence === "number" ? data.confidence : 0,
    metadata,
    createdAt: text(data, "createdAt"),
    updatedAt: text(data, "updatedAt"),
    observedAt: optionalText(data, "observedAt"),
    validFrom: optionalText(data, "validFrom"),
    validTo: optionalText(data, "validTo"),
    expiresAt: optionalText(data, "expiresAt"),
    replacedBy: typeof data.replacedBy === "number" ? data.replacedBy : undefined,
    lastAccessedAt: optionalText(data, "lastAccessedAt"),
    accessCount: typeof data.accessCount === "number" ? data.accessCount : undefined,
    entities: Array.isArray(data.entities) ? data.entities.filter((e): e is string => typeof e === "string") : undefined,
    status: optionalText(data, "status"),
    visibility: optionalText(data, "visibility"),
    team: optionalText(data, "team"),
    score: typeof data.score === "number" ? data.score : undefined,
  }
}

function parsePassage(data: Record<string, unknown>): SourcePassage {
  return {
    title: text(data, "title"),
    path: text(data, "path"),
    snippet: text(data, "snippet"),
    score: typeof data.score === "number" ? data.score : undefined,
  }
}

function parseWiki(data: Record<string, unknown>): WikiHit {
  return {
    path: text(data, "path"),
    title: text(data, "title"),
    snippet: text(data, "snippet"),
    score: typeof data.score === "number" ? data.score : undefined,
    content: optionalText(data, "content"),
  }
}

function parseFact(data: Record<string, unknown>): GraphFact {
  const evidence = Array.isArray(data.evidence) ? data.evidence.filter(isRecord) : []
  return {
    subject: text(data, "subject"),
    predicate: text(data, "predicate"),
    object: text(data, "object"),
    statement: text(data, "statement"),
    date: optionalText(data, "date"),
    confidence: typeof data.confidence === "number" ? data.confidence : 0,
    evidence: evidence.map((item) => ({
      sourcePath: text(item, "sourcePath"),
      page: typeof item.page === "number" ? item.page : undefined,
      quote: text(item, "quote"),
    })),
  }
}

function memories(raw: unknown): Memory[] {
  return Array.isArray(raw) ? raw.filter(isRecord).map(parseMemory) : []
}

function pastMessages(raw: unknown): PastMessage[] {
  if (!Array.isArray(raw)) return []
  return raw.filter(isRecord).map((item) => ({
    id: number(item, "id"),
    sessionId: text(item, "sessionId"),
    speaker: text(item, "speaker"),
    content: text(item, "content"),
    context: text(item, "context"),
    score: typeof item.score === "number" ? item.score : 0,
  }))
}

function events(raw: unknown): MemoryEvent[] {
  if (!Array.isArray(raw)) throw new LlmWikiError("memory add response is missing results")
  return raw.filter(isRecord).map((item) => ({
    id: number(item, "id"),
    memory: text(item, "memory"),
    event: text(item, "event"),
    previous: optionalText(item, "previous"),
  }))
}

function deletedCount(value: unknown): number {
  if (typeof value !== "number" || !Number.isFinite(value)) throw new LlmWikiError("memory delete response is missing deleted")
  return value
}

function number(data: Record<string, unknown>, key: string): number {
  const value = data[key]
  if (typeof value !== "number" || !Number.isFinite(value)) throw new LlmWikiError(`${key} must be a number`)
  return value
}

function text(data: Record<string, unknown>, key: string): string {
  const value = data[key]
  return typeof value === "string" ? value : ""
}

function optionalText(data: Record<string, unknown>, key: string): string | undefined {
  const value = data[key]
  return typeof value === "string" ? value : undefined
}

function record(value: unknown, context: string): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) throw new LlmWikiError(`${context}: expected JSON object`)
  return value as Record<string, unknown>
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

function pick(...values: Array<string | undefined>): string | undefined {
  return values.find((value) => typeof value === "string" && value.trim() !== "")?.trim()
}

function first(...values: Array<string | undefined>): string | undefined {
  return values.find((value) => typeof value === "string" && value.trim() !== "")
}

function readEnv(name: string): string | undefined {
  return typeof process === "undefined" ? undefined : process.env[name]
}

function splitBase(baseUrl: string): { baseUrl: string; suffix?: string } {
  const raw = (baseUrl.trim() || DEFAULT_BASE_URL).replace(/\/+$/, "")
  for (const suffix of [SERVER_PREFIX, DESKTOP_PREFIX]) {
    if (raw.endsWith(suffix)) return { baseUrl: raw.slice(0, -suffix.length), suffix }
  }
  return { baseUrl: raw }
}
