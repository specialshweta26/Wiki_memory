import type { FileNode } from "@/types/wiki"

const BASE = "http://127.0.0.1:8793"

async function call<T>(url: string, init?: RequestInit): Promise<T> {
  let response: Response
  try {
    response = await fetch(url, init)
  } catch {
    throw new Error("The folder picker is not running. Restart the web app and try again.")
  }
  const body = await response.json()
  if (!response.ok) throw new Error(body.error || "Could not use that folder")
  return body
}

export async function pickLocalFolder(): Promise<string | null> {
  const body = await call<{ path: string | null }>(`${BASE}/pick-folder`, { method: "POST" })
  return body.path
}

export async function pickLocalFiles(): Promise<string[]> {
  const body = await call<{ paths: string[] }>(`${BASE}/pick-files`, { method: "POST" })
  return body.paths ?? []
}

export async function localStat(path: string): Promise<{ size: number; mtimeMs: number }> {
  return call(`${BASE}/stat?path=${encodeURIComponent(path)}`)
}

export async function localCopy(from: string, to: string): Promise<void> {
  await call(`${BASE}/copy`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ from, to }),
  })
}

export async function localReadBase64(path: string): Promise<{ base64: string; mimeType: string }> {
  return call(`${BASE}/base64?path=${encodeURIComponent(path)}`)
}

export async function localRead(path: string): Promise<string> {
  const body = await call<{ content: string }>(`${BASE}/read?path=${encodeURIComponent(path)}`)
  return body.content
}

export async function localWrite(path: string, contents: string): Promise<void> {
  await call(`${BASE}/write`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ path, contents }),
  })
}

export async function localMkdir(path: string): Promise<void> {
  await call(`${BASE}/mkdir`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ path }),
  })
}

export async function localList(path: string, includeHidden = false, maxDepth = 6): Promise<FileNode[]> {
  const body = await call<{ nodes: FileNode[] }>(
    `${BASE}/list?path=${encodeURIComponent(path)}&hidden=${includeHidden ? "1" : "0"}&depth=${maxDepth}`,
  )
  return body.nodes
}

export async function localExists(path: string): Promise<boolean> {
  const body = await call<{ exists: boolean }>(`${BASE}/exists?path=${encodeURIComponent(path)}`)
  return body.exists
}

export async function localDelete(path: string): Promise<void> {
  await call(`${BASE}/delete?path=${encodeURIComponent(path)}`, { method: "DELETE" })
}
