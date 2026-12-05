import { SERVER_MODE, serverFetch } from "./server"

export type UnlistenFn = () => void
type Handler = (event: { event: string; payload: unknown }) => void

const handlers = new Map<string, Set<Handler>>()
let polling = false
let stream: EventSource | null = null
/** Last event id seen, shared by the stream and the long-poll fallback. */
let cursor: number | null = null

function dispatch(item: { event: string; payload: unknown }) {
  for (const handler of handlers.get(item.event) ?? []) {
    try {
      handler({ event: item.event, payload: item.payload })
    } catch (err) {
      console.error(`[events] ${item.event} handler failed`, err)
    }
  }
}

/**
 * Receive the server's per-user events over Server-Sent Events. The browser
 * reconnects on its own and resumes from the last id. If the stream is
 * refused (signed out, or an older server), fall back to long-polling.
 */
function openStream() {
  if (stream || polling) return
  if (typeof EventSource === "undefined") {
    void pollLoop()
    return
  }
  const url = cursor === null ? "/api/v1/events/stream" : `/api/v1/events/stream?after=${cursor}`
  const source = new EventSource(url, { withCredentials: true })
  stream = source
  source.onmessage = (message) => {
    try {
      const item = JSON.parse(message.data) as { id?: number; event: string; payload: unknown }
      if (typeof item.id === "number") cursor = item.id
      dispatch(item)
    } catch (err) {
      console.error("[events] bad event", err)
    }
  }
  source.onerror = () => {
    // CLOSED means the browser gave up (an HTTP error, not a dropped connection).
    if (source.readyState === EventSource.CLOSED) {
      source.close()
      if (stream === source) stream = null
      if (handlers.size > 0) void pollLoop()
    }
  }
}

function closeStream() {
  stream?.close()
  stream = null
}

/** Long-poll the server's per-user event queue and dispatch by name. */
async function pollLoop() {
  if (polling) return
  polling = true
  let delay = 1000
  while (handlers.size > 0) {
    try {
      const url: string = cursor === null ? "/api/v1/events" : `/api/v1/events?after=${cursor}`
      const response = await serverFetch(url)
      if (response.status === 401) break
      const body = (await response.json()) as { events?: Array<{ event: string; payload: unknown }>; cursor?: number }
      cursor = body.cursor ?? cursor
      for (const item of body.events ?? []) dispatch(item)
      delay = 1000
    } catch {
      await new Promise((resolve) => setTimeout(resolve, delay))
      delay = Math.min(delay * 2, 15000)
    }
  }
  polling = false
}

export async function listen(event: string, handler: Handler): Promise<UnlistenFn> {
  if (!SERVER_MODE) return () => {}
  const set = handlers.get(event) ?? new Set<Handler>()
  set.add(handler)
  handlers.set(event, set)
  openStream()
  return () => {
    set.delete(handler)
    if (set.size === 0) handlers.delete(event)
    if (handlers.size === 0) closeStream()
  }
}
