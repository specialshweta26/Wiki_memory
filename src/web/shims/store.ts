import { SERVER_MODE, serverFetch, serverJson } from "./server"

type Bucket = { map: Map<string, unknown>; persist: () => void }

const buckets = new Map<string, Promise<Bucket>>()

function localBucket(name: string): Bucket {
  const key = `llm-wiki-store:${name}`
  let data: Record<string, unknown> = {}
  try {
    data = JSON.parse(localStorage.getItem(key) || "{}")
  } catch {
    data = {}
  }
  const map = new Map(Object.entries(data))
  return { map, persist: () => localStorage.setItem(key, JSON.stringify(Object.fromEntries(map))) }
}

/** Settings kept on the server per user. Every `load` of the same name shares
 * one map, so modules cannot overwrite each other's keys. Model settings come
 * from the server and cannot be changed from the browser. */
async function serverBucket(name: string): Promise<Bucket> {
  const url = `/api/v1/store/${encodeURIComponent(name)}`
  const body = await serverJson<{ data: Record<string, unknown> }>(url).catch(() => ({ data: {} }))
  const map = new Map(Object.entries(body.data ?? {}))
  let timer: ReturnType<typeof setTimeout> | null = null
  const persist = () => {
    if (timer) clearTimeout(timer)
    timer = setTimeout(() => {
      void serverFetch(url, {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(Object.fromEntries(map)),
      }).catch((err) => console.error(`[store] saving ${name} failed`, err))
    }, 300)
  }
  return { map, persist }
}

function bucket(name: string): Promise<Bucket> {
  let existing = buckets.get(name)
  if (!existing) {
    existing = SERVER_MODE ? serverBucket(name) : Promise.resolve(localBucket(name))
    buckets.set(name, existing)
  }
  return existing
}

export async function load(name: string, _options?: { autoSave?: boolean; defaults?: Record<string, unknown> }) {
  const { map, persist } = await bucket(name)
  return {
    async get<T>(item: string): Promise<T | undefined> {
      return map.get(item) as T | undefined
    },
    async set(item: string, value: unknown) {
      map.set(item, value)
      persist()
    },
    async delete(item: string) {
      map.delete(item)
      persist()
    },
    async save() {
      persist()
    },
    async has(item: string) {
      return map.has(item)
    },
    async keys() {
      return [...map.keys()]
    },
    async entries() {
      return [...map.entries()]
    },
  }
}
