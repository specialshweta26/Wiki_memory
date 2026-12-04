/**
 * `@tauri-apps/plugin-http` for the browser builds.
 *
 * In the hosted web app, a page cannot read most other sites (CORS), so
 * cross-origin GETs (Sources → URLs, web reads) go through the server's
 * guarded fetch, `GET /api/v1/fetch?url=…` (src-tauri/src/server/fetch_proxy.rs),
 * and come back as an ordinary Response with the page's status and type.
 * Everything else is the browser's own fetch.
 */
declare const __LLM_WIKI_SERVER__: boolean | undefined

const native = globalThis.fetch.bind(globalThis)

const SERVER = typeof __LLM_WIKI_SERVER__ !== "undefined" && Boolean(__LLM_WIKI_SERVER__) && typeof window !== "undefined"

/** Whether a request has to go through the server: a GET to another origin. */
export function shouldProxy(url: string, method: string, origin: string): boolean {
  if (method.toUpperCase() !== "GET") return false
  try {
    const target = new URL(url, origin)
    return (target.protocol === "http:" || target.protocol === "https:") && target.origin !== origin
  } catch {
    return false
  }
}

function requestUrl(input: RequestInfo | URL): string {
  if (typeof input === "string") return input
  if (input instanceof URL) return input.href
  return input.url
}

export const fetch: typeof globalThis.fetch = async (input, init) => {
  const method = init?.method ?? (input instanceof Request ? input.method : "GET")
  if (!SERVER || !shouldProxy(requestUrl(input), method, window.location.origin)) return native(input, init)
  const target = new URL(requestUrl(input), window.location.origin).href
  const response = await native(`/api/v1/fetch?url=${encodeURIComponent(target)}`, {
    credentials: "same-origin",
    signal: init?.signal ?? (input instanceof Request ? input.signal : undefined),
  })
  if (!response.ok) {
    const body = (await response.json().catch(() => ({}))) as { error?: string }
    throw new TypeError(body.error || `Fetching ${target} failed (${response.status})`)
  }
  const status = Number(response.headers.get("x-upstream-status") || "200")
  const headers = new Headers({ "content-type": response.headers.get("x-upstream-content-type") || "application/octet-stream" })
  const body = await response.arrayBuffer()
  headers.set("content-length", String(body.byteLength))
  const bodyless = [101, 204, 205, 304].includes(status)
  return new Response(bodyless ? null : body, { status: status >= 200 && status <= 599 ? status : 200, headers })
}
