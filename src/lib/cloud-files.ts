const BASE = "http://127.0.0.1:8792"
export const GCS_BUCKET = "llm-wiki-linen-airway-452407-d5"

export function isCloudPath(path: string): boolean {
  return path.replace(/\\/g, "/").startsWith("gs://") || path.replace(/\\/g, "/").startsWith(`/cloud/`)
}

export function cloudProjectPath(name: string): string {
  const slug = name.trim().toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "project"
  return `gs://${GCS_BUCKET}/projects/${slug}`
}

async function call<T>(url: string, init?: RequestInit): Promise<T> {
  const response = await fetch(url, init)
  const body = await response.json()
  if (!response.ok) throw new Error(body.error || "Google Cloud Storage request failed")
  return body
}

export async function cloudRead(path: string): Promise<string> {
  const body = await call<{ content: string }>(`${BASE}/object?path=${encodeURIComponent(path)}`)
  return body.content
}

export async function cloudWrite(path: string, contents: string): Promise<void> {
  await call(`${BASE}/object`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ path, contents }),
  })
}

export async function cloudList(path: string) {
  const body = await call<{ nodes: unknown[] }>(`${BASE}/list?path=${encodeURIComponent(path)}`)
  return body.nodes
}

export async function cloudExists(path: string): Promise<boolean> {
  const body = await call<{ exists: boolean }>(`${BASE}/exists?path=${encodeURIComponent(path)}`)
  return body.exists
}

export async function cloudDelete(path: string): Promise<void> {
  await call(`${BASE}/object?path=${encodeURIComponent(path)}`, { method: "DELETE" })
}
