import { pickLocalFiles, pickLocalFolder } from "@/lib/local-files"
import { SERVER_MODE, getMe, serverFetch, type ServerWorkspace } from "./server"

/** Ask the browser for files and upload them to the user's personal
 * workspace (`.uploads`); returns their server paths, which the app then
 * copies where they belong (e.g. raw/sources). */
async function uploadFiles(multiple: boolean): Promise<string[]> {
  const files = await new Promise<File[]>((resolve) => {
    const input = document.createElement("input")
    input.type = "file"
    input.multiple = multiple
    input.style.display = "none"
    input.addEventListener("change", () => resolve([...(input.files ?? [])]))
    input.addEventListener("cancel", () => resolve([]))
    document.body.appendChild(input)
    input.click()
    setTimeout(() => input.remove(), 60_000)
  })
  if (files.length === 0) return []
  const me = await getMe()
  const home = me.workspaces.find((w) => w.kind === "personal")
  if (!home) throw new Error("Your account has no personal workspace")
  const dir = `${home.path}/.uploads/${Date.now()}`
  const paths: string[] = []
  for (const file of files) {
    const response = await serverFetch(
      `/api/v1/upload?dir=${encodeURIComponent(dir)}&name=${encodeURIComponent(file.name)}`,
      { method: "POST", body: file },
    )
    const body = await response.json().catch(() => ({}))
    if (!response.ok || body.ok === false) throw new Error(body.error || `Upload of ${file.name} failed`)
    paths.push(body.path)
  }
  return paths
}

/** Choose one of the user's workspaces (shown instead of a folder dialog). */
async function pickWorkspace(): Promise<string | null> {
  const me = await getMe()
  if (me.workspaces.length === 0) return null
  if (me.workspaces.length === 1) return me.workspaces[0].path
  return new Promise((resolve) => {
    const overlay = document.createElement("div")
    overlay.style.cssText = "position:fixed;inset:0;z-index:9999;background:rgba(0,0,0,.4);display:flex;align-items:center;justify-content:center;padding:16px"
    const panel = document.createElement("div")
    panel.style.cssText = "background:var(--background,#fff);color:var(--foreground,#111);border-radius:10px;min-width:280px;max-width:420px;width:100%;padding:16px;box-shadow:0 10px 40px rgba(0,0,0,.25);font:14px system-ui"
    const title = document.createElement("div")
    title.textContent = "Open a workspace"
    title.style.cssText = "font-weight:600;margin-bottom:10px"
    panel.appendChild(title)
    const done = (value: string | null) => {
      overlay.remove()
      resolve(value)
    }
    const label = (w: ServerWorkspace) => `${w.kind === "personal" ? "Personal" : w.name}${w.role === "viewer" ? " (read only)" : ""}`
    for (const workspace of me.workspaces) {
      const button = document.createElement("button")
      button.textContent = label(workspace)
      button.style.cssText = "display:block;width:100%;text-align:left;padding:8px 10px;margin:4px 0;border:1px solid rgba(128,128,128,.35);border-radius:6px;background:transparent;color:inherit;cursor:pointer"
      button.onclick = () => done(workspace.path)
      panel.appendChild(button)
    }
    const cancel = document.createElement("button")
    cancel.textContent = "Cancel"
    cancel.style.cssText = "margin-top:8px;padding:6px 10px;border:none;background:transparent;color:inherit;opacity:.7;cursor:pointer"
    cancel.onclick = () => done(null)
    panel.appendChild(cancel)
    overlay.onclick = (e) => {
      if (e.target === overlay) done(null)
    }
    overlay.appendChild(panel)
    document.body.appendChild(overlay)
  })
}

export async function open(options?: { directory?: boolean; multiple?: boolean }): Promise<string | string[] | null> {
  if (SERVER_MODE) {
    if (options?.directory) return pickWorkspace()
    const paths = await uploadFiles(Boolean(options?.multiple))
    if (paths.length === 0) return null
    return options?.multiple ? paths : paths[0]
  }
  if (options?.directory) return pickLocalFolder()
  const files = await pickLocalFiles()
  if (files.length === 0) return null
  return options?.multiple ? files : files[0]
}

export async function save(): Promise<null> {
  return null
}

export async function message(text: string) {
  console.warn(text)
}
