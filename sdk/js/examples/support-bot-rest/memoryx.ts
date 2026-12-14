/**
 * Every Memoryx call the support bot makes, as plain HTTP (no SDK).
 *
 * Base: `${MEMORYX_URL}/api/v1/agent`, header `Authorization: Bearer lwk_…`.
 * Full reference: `${MEMORYX_URL}/api/v1/agent/openapi.json`.
 */

export const MEMORYX_URL = (process.env.MEMORYX_URL ?? "https://memoryx.onrender.com").replace(/\/+$/, "")
const BASE = `${MEMORYX_URL}/api/v1/agent`
export const SOP_FOLDER = "raw/sources/sops/"

type Json = Record<string, any>

export interface SopHit {
  path: string
  title?: string
  snippet: string
  score?: number
}

export interface Memory {
  id: number
  content: string
  kind?: string
  userId?: string
  visibility?: string
}

export class MemoryxError extends Error {
  constructor(message: string, readonly status: number) {
    super(message)
  }
}

export class Memoryx {
  readonly project: string
  private readonly token: string

  constructor(token = process.env.MEMORYX_SERVICE_KEY ?? "", project = process.env.SOP_PROJECT_ID ?? "current") {
    if (!token) throw new Error("Set MEMORYX_SERVICE_KEY (or pass a key)")
    this.token = token
    this.project = encodeURIComponent(project)
  }

  async call<T = Json>(method: string, path: string, body?: Json, query?: Record<string, string>): Promise<T> {
    const url = new URL(BASE + path)
    for (const [k, v] of Object.entries(query ?? {})) if (v) url.searchParams.set(k, v)
    const response = await fetch(url, {
      method,
      headers: { Authorization: `Bearer ${this.token}`, ...(body ? { "Content-Type": "application/json" } : {}) },
      body: body ? JSON.stringify(body) : undefined,
      signal: AbortSignal.timeout(60_000),
    })
    const data = (await response.json().catch(() => ({}))) as Json
    if (!response.ok || data.ok === false) {
      throw new MemoryxError(`${method} ${path}: HTTP ${response.status}: ${data.error ?? response.statusText}`, response.status)
    }
    return data as T
  }

  // ── Organisation brain: SOPs and approved lessons ─────────────────────

  /** POST /projects/{id}/sources/search: SOP passages (and graph facts from them) only. */
  async searchSops(query: string, topK = 4): Promise<SopHit[]> {
    const body = { query, topK, maxChars: 1500, preferPaths: [SOP_FOLDER] }
    const { results = [] } = await this.call<{ results?: SopHit[] }>("POST", `/projects/${this.project}/sources/search`, body)
    return results.filter((hit) => hit.path.startsWith(SOP_FOLDER) || hit.path.startsWith("kg:"))
  }

  /** POST /org/memories/search: approved organisation and team memory. */
  async searchLessons(query: string, userId: string, limit = 4): Promise<Memory[]> {
    const { memories = [] } = await this.call<{ memories?: Memory[] }>("POST", "/org/memories/search", { query, userId, limit, scopes: ["org", "team"] })
    return memories
  }

  /** POST /org/memories: from a non-admin, a proposal an admin approves. */
  async proposeLesson(content: string, userId: string): Promise<{ results?: { event: string }[] }> {
    return this.call("POST", "/org/memories", { content, visibility: "org", userId, kind: "procedure" })
  }

  // ── Customer brain: one per customer (service key + userId) ───────────

  /** POST /projects/{id}/context: prompt-ready memory of this customer only. */
  async customerContext(query: string, userId: string, agentId: string): Promise<string> {
    const body = { query, userId, agentId, scopes: ["user"], maxTokens: 800 }
    const { result } = await this.call<{ result?: { context?: string } }>("POST", `/projects/${this.project}/context`, body)
    return result?.context ?? ""
  }

  /** POST /projects/{id}/memories/search */
  async searchMemory(query: string, userId: string, agentId: string): Promise<Memory[]> {
    const { memories = [] } = await this.call<{ memories?: Memory[] }>("POST", `/projects/${this.project}/memories/search`, { query, userId, agentId, limit: 8 })
    return memories
  }

  /** POST /projects/{id}/memories with content: stored as written. */
  async remember(content: string, userId: string, agentId: string): Promise<void> {
    await this.call("POST", `/projects/${this.project}/memories`, { content, userId, agentId })
  }

  /** POST /projects/{id}/memories with messages: the server's model extracts lasting memories (async). */
  async captureTurn(userText: string, reply: string, userId: string, agentId: string): Promise<void> {
    const messages = [{ role: "user", content: userText }, { role: "assistant", content: reply }]
    await this.call("POST", `/projects/${this.project}/memories`, { messages, userId, agentId, infer: true, async: true })
  }

  /** DELETE /projects/{id}/memories?userId=…: erase one customer (right to erasure). */
  async forgetCustomer(userId: string): Promise<number> {
    const { deleted = 0 } = await this.call<{ deleted?: number }>("DELETE", `/projects/${this.project}/memories`, undefined, { userId })
    return deleted
  }

  // ── Loading SOPs ──────────────────────────────────────────────────────

  /** POST /projects/{id}/sync/{connector}: idempotent; new and changed documents are ingested. */
  async syncDocuments(connector: string, table: string, upserts: Json[], runId: string): Promise<Json> {
    return this.call("POST", `/projects/${this.project}/sync/${encodeURIComponent(connector)}`, { table, upserts, deletes: [], runId })
  }

  /** POST /projects/{id}/sync/{connector}/finish: documents not sent in this run are removed. */
  async syncFinish(connector: string, table: string, runId: string): Promise<Json> {
    return this.call("POST", `/projects/${this.project}/sync/${encodeURIComponent(connector)}/finish`, { table, runId })
  }
}
