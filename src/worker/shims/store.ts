import { serverCall } from "./runtime"

/** Settings of the acting user, read from the server (read-only here). */
const cache = new Map<string, Promise<Map<string, unknown>>>()

export function resetStoreCache() {
  cache.clear()
}

export async function load(name: string) {
  let entry = cache.get(name)
  if (!entry) {
    entry = serverCall<{ data: Record<string, unknown> }>(`/api/v1/store/${encodeURIComponent(name)}`)
      .then((b) => new Map(Object.entries(b.data ?? {})))
      .catch(() => new Map())
    cache.set(name, entry)
  }
  const map = await entry
  return {
    async get<T>(key: string) {
      return map.get(key) as T | undefined
    },
    async set(key: string, value: unknown) {
      map.set(key, value)
    },
    async delete(key: string) {
      map.delete(key)
    },
    async save() {},
    async has(key: string) {
      return map.has(key)
    },
    async keys() {
      return [...map.keys()]
    },
    async entries() {
      return [...map.entries()]
    },
  }
}
