const memory = new Map<string, Map<string, unknown>>()

function bucket(name: string) {
  const key = `llm-wiki-store:${name}`
  let data: Record<string, unknown> = {}
  try {
    data = JSON.parse(localStorage.getItem(key) || "{}")
  } catch {
    data = {}
  }
  const map = new Map(Object.entries(data))
  memory.set(name, map)
  return { key, map }
}

export async function load(name: string, _options?: { autoSave?: boolean; defaults?: Record<string, unknown> }) {
  const { key, map } = bucket(name)
  const persist = () => localStorage.setItem(key, JSON.stringify(Object.fromEntries(map)))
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
  }
}
