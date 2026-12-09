/**
 * Worker runtime context: which server to call and on whose behalf. The
 * worker authenticates with LLM_WIKI_WORKER_TOKEN and acts as the user who
 * queued the job, so the server's path guard still applies their access.
 */
const RAW_SERVER_URL = (process.env.LLM_WIKI_SERVER_URL || "http://127.0.0.1:8080").trim()
// A bare "host:port" (as Render's fromService gives) is an HTTP address.
export const SERVER_URL = (/^[a-z]+:\/\//i.test(RAW_SERVER_URL) ? RAW_SERVER_URL : `http://${RAW_SERVER_URL}`).replace(/\/+$/, "")
export const WORKER_TOKEN = process.env.LLM_WIKI_WORKER_TOKEN || ""

let actingUser = ""

export function setActingUser(userId: string) {
  actingUser = userId
}

export function workerHeaders(extra: Record<string, string> = {}): Record<string, string> {
  return {
    "x-llm-wiki-worker": WORKER_TOKEN,
    ...(actingUser ? { "x-llm-wiki-act-as": actingUser } : {}),
    ...extra,
  }
}

export async function serverCall<T>(path: string, init: { method?: string; body?: unknown } = {}): Promise<T> {
  const response = await fetch(`${SERVER_URL}${path}`, {
    method: init.method ?? (init.body === undefined ? "GET" : "POST"),
    headers: workerHeaders({ "content-type": "application/json" }),
    body: init.body === undefined ? undefined : JSON.stringify(init.body),
  })
  const body = (await response.json().catch(() => ({}))) as { ok?: boolean; error?: string }
  if (!response.ok || body.ok === false) throw new Error(body.error || `${path} failed (${response.status})`)
  return body as T
}
