/**
 * Helpers for the web app served by llm-wiki-server (`__LLM_WIKI_SERVER__`):
 * same-origin JSON calls with the session cookie, and a signed-out signal.
 */
export const SERVER_MODE = typeof __LLM_WIKI_SERVER__ !== "undefined" && __LLM_WIKI_SERVER__

export const SIGNED_OUT_EVENT = "llm-wiki:signed-out"

export async function serverFetch(path: string, init: RequestInit = {}): Promise<Response> {
  const response = await fetch(path, { credentials: "same-origin", ...init })
  if (response.status === 401) window.dispatchEvent(new Event(SIGNED_OUT_EVENT))
  return response
}

export async function serverJson<T>(path: string, init: RequestInit = {}): Promise<T> {
  const response = await serverFetch(path, {
    ...init,
    headers: { "content-type": "application/json", ...(init.headers ?? {}) },
  })
  const body = await response.json().catch(() => ({}))
  if (!response.ok || body.ok === false) throw new Error(body.error || `Request failed (${response.status})`)
  return body as T
}

export interface ServerWorkspace {
  id: string
  name: string
  kind: "personal" | "shared"
  role: "owner" | "editor" | "viewer"
  path: string
}

export interface ServerMe {
  user: { id: string; email: string; name: string; role: "admin" | "member" }
  org: { id: string; name: string }
  workspaces: ServerWorkspace[]
}

let meCache: Promise<ServerMe> | null = null

export function getMe(): Promise<ServerMe> {
  meCache ??= serverJson<ServerMe>("/api/v1/auth/me").catch((err) => {
    meCache = null
    throw err
  })
  return meCache
}
