import { SERVER_MODE, serverFetch } from "./server"

const SAFE: Record<string, unknown> = {
  clip_server_status: "stopped",
  api_server_reload_config: "ok",
  set_close_behavior: "ok",
}

// Desktop-backed web mode talks to the local app; the server build talks to
// llm-wiki-server on the same origin.
const BRIDGE = SERVER_MODE ? "/api/v1/bridge" : "http://127.0.0.1:19828/api/v1/bridge"

export async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (command in SAFE) return SAFE[command] as T
  let response: Response
  try {
    const init: RequestInit = {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ command, args: args ?? {} }),
    }
    response = SERVER_MODE ? await serverFetch(BRIDGE, init) : await fetch(BRIDGE, init)
  } catch {
    throw new Error(SERVER_MODE ? "The server could not be reached. Check your connection and retry." : "The desktop backend is not running. Start it, then retry.")
  }
  const body = await response.json().catch(() => ({}))
  if (!response.ok || body.ok === false) {
    throw new Error(body.error || `${command} failed`)
  }
  return body.result as T
}

/** URL for showing a workspace file (images, PDFs) in the page. */
export function convertFileSrc(path: string) {
  if (!SERVER_MODE || /^(https?:|data:|blob:)/.test(path)) return path
  return `/api/v1/file?path=${encodeURIComponent(path)}`
}
