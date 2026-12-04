import { getMe, serverFetch } from "@/web/shims/server"

/** A browser-picked file's place in its folder: "notes/hr/leave.md" → ["notes", "hr"], "leave.md". */
export function folderParts(relativePath: string): { dirs: string[]; name: string } | null {
  const parts = relativePath.split("/").filter(Boolean)
  const name = parts.pop()
  // Hidden files and odd segments are not uploaded (the server refuses dot names).
  if (!name || name.startsWith(".") || parts.some((p) => p === "." || p === ".." || p.startsWith("."))) return null
  return { dirs: parts, name }
}

/**
 * Web app: ask the browser for a folder and upload it, subfolders kept, to
 * the user's personal workspace (`.uploads/<time>/<folder>`). Returns that
 * folder's server path, which the source import then reads like a local
 * folder; null when nothing was picked.
 */
export async function uploadLocalFolder(onProgress?: (done: number, total: number) => void): Promise<string | null> {
  const files = await new Promise<File[]>((resolve) => {
    const input = document.createElement("input")
    input.type = "file"
    input.multiple = true
    input.setAttribute("webkitdirectory", "")
    input.style.display = "none"
    input.addEventListener("change", () => resolve([...(input.files ?? [])]))
    input.addEventListener("cancel", () => resolve([]))
    document.body.appendChild(input)
    input.click()
    setTimeout(() => input.remove(), 60_000)
  })
  const entries = files
    .map((file) => ({ file, parts: folderParts(file.webkitRelativePath || file.name) }))
    .filter((e): e is { file: File; parts: { dirs: string[]; name: string } } => e.parts !== null)
  if (entries.length === 0) return null
  const me = await getMe()
  const home = me.workspaces.find((w) => w.kind === "personal")
  if (!home) throw new Error("Your account has no personal workspace")
  const base = `${home.path}/.uploads/${Date.now()}`
  const root = entries[0].parts.dirs[0] ?? "folder"
  let done = 0
  for (const { file, parts } of entries) {
    const dir = [base, ...(parts.dirs.length > 0 ? parts.dirs : [root])].join("/")
    const response = await serverFetch(`/api/v1/upload?dir=${encodeURIComponent(dir)}&name=${encodeURIComponent(parts.name)}`, { method: "POST", body: file })
    const body = (await response.json().catch(() => ({}))) as { ok?: boolean; error?: string }
    if (!response.ok || body.ok === false) throw new Error(body.error || `Upload of ${parts.name} failed`)
    onProgress?.(++done, entries.length)
  }
  return `${base}/${root}`
}
