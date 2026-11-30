import { SERVER_MODE, serverFetch } from "./server"

export type UnlistenFn = () => void
type Handler = (event: { event: string; payload: unknown }) => void

const handlers = new Map<string, Set<Handler>>()
let polling = false

/** Long-poll the server's per-user event queue and dispatch by name. */
async function pollLoop() {
  if (polling) return
  polling = true
  let cursor: number | null = null
  let delay = 1000
  while (handlers.size > 0) {
    try {
      const url: string = cursor === null ? "/api/v1/events" : `/api/v1/events?after=${cursor}`
      const response = await serverFetch(url)
      if (response.status === 401) break
      const body = (await response.json()) as { events?: Array<{ event: string; payload: unknown }>; cursor?: number }
      cursor = body.cursor ?? cursor
      for (const item of body.events ?? []) {
        for (const handler of handlers.get(item.event) ?? []) {
          try {
            handler({ event: item.event, payload: item.payload })
          } catch (err) {
            console.error(`[events] ${item.event} handler failed`, err)
          }
        }
      }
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
  void pollLoop()
  return () => {
    set.delete(handler)
    if (set.size === 0) handlers.delete(event)
  }
}
