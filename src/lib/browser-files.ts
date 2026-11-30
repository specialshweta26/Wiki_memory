import type { FileNode } from "@/types/wiki"

const PREFIX = "browser://"
const DB_NAME = "llm-wiki-browser-folders"
const STORE = "handles"

const memory = new Map<string, FileSystemDirectoryHandle>()

export function isBrowserPath(path: string): boolean {
  return path.replace(/\\/g, "/").startsWith(PREFIX)
}

export function browserDirectoryPicker():
  | ((options?: { mode?: "read" | "readwrite" }) => Promise<FileSystemDirectoryHandle>)
  | undefined {
  return (window as Window & {
    showDirectoryPicker?: (options?: { mode?: "read" | "readwrite" }) => Promise<FileSystemDirectoryHandle>
  }).showDirectoryPicker
}

export async function rememberBrowserDirectory(handle: FileSystemDirectoryHandle): Promise<string> {
  const id = crypto.randomUUID()
  memory.set(id, handle)
  await saveHandle(id, handle)
  return `${PREFIX}${id}/${handle.name}`
}

export async function pickBrowserDirectory(): Promise<string | null> {
  const picker = browserDirectoryPicker()
  if (!picker) {
    throw new Error("This browser cannot open a folder picker. Type the full parent folder path instead.")
  }
  try {
    const handle = await picker({ mode: "readwrite" })
    return rememberBrowserDirectory(handle)
  } catch (err) {
    if (err instanceof DOMException && err.name === "AbortError") return null
    throw err
  }
}

export async function browserRead(path: string): Promise<string> {
  const file = await fileHandle(path, false)
  return file.getFile().then((blob) => blob.text())
}

export async function browserWrite(path: string, contents: string): Promise<void> {
  const file = await fileHandle(path, true)
  const writable = await file.createWritable()
  await writable.write(contents)
  await writable.close()
}

export async function browserDelete(path: string): Promise<void> {
  const { parent, name } = await parentHandle(path, false)
  await parent.removeEntry(name, { recursive: true })
}

export async function browserMkdir(path: string): Promise<void> {
  const { parent, name } = await parentHandle(path, true)
  await parent.getDirectoryHandle(name, { create: true })
}

export async function browserExists(path: string): Promise<boolean> {
  try {
    await resolve(path, false)
    return true
  } catch {
    return false
  }
}

export async function browserList(
  path: string,
  includeHidden = false,
  maxDepth = 6,
): Promise<FileNode[]> {
  const dir = await directoryHandle(path)
  return listChildren(dir, path.replace(/\/+$/, ""), includeHidden, maxDepth)
}

/** File System Access API members that TypeScript's DOM types do not declare yet. */
type BrowsableDirectory = FileSystemDirectoryHandle & {
  entries(): AsyncIterableIterator<[string, FileSystemDirectoryHandle | FileSystemFileHandle]>
  requestPermission(descriptor: { mode: "read" | "readwrite" }): Promise<PermissionState>
}

async function listChildren(
  dir: FileSystemDirectoryHandle,
  dirPath: string,
  includeHidden: boolean,
  depth: number,
): Promise<FileNode[]> {
  const nodes: FileNode[] = []
  for await (const [name, handle] of (dir as BrowsableDirectory).entries()) {
    if (!includeHidden && name.startsWith(".")) continue
    const childPath = `${dirPath}/${name}`
    if (handle.kind === "directory") {
      const children = depth > 1 ? await listChildren(handle, childPath, includeHidden, depth - 1) : []
      nodes.push({ name, path: childPath, is_dir: true, children })
    } else {
      nodes.push({ name, path: childPath, is_dir: false })
    }
  }
  nodes.sort((a, b) => Number(b.is_dir) - Number(a.is_dir) || a.name.localeCompare(b.name))
  return nodes
}

async function directoryHandle(path: string): Promise<FileSystemDirectoryHandle> {
  const resolved = await resolve(path, true)
  if (resolved.kind !== "directory") throw new Error("Not a folder")
  return resolved
}

async function fileHandle(path: string, create: boolean): Promise<FileSystemFileHandle> {
  const resolved = await resolve(path, create)
  if (resolved.kind !== "file") throw new Error("Not a file")
  return resolved
}

async function resolve(path: string, create: boolean): Promise<FileSystemDirectoryHandle | FileSystemFileHandle> {
  const { root, parts } = await rootHandle(path)
  if (parts.length === 0) return root
  let current: FileSystemDirectoryHandle = root
  for (let i = 0; i < parts.length - 1; i++) {
    current = await current.getDirectoryHandle(parts[i], { create })
  }
  const leaf = parts[parts.length - 1]
  try {
    return await current.getDirectoryHandle(leaf)
  } catch {
    return current.getFileHandle(leaf, { create })
  }
}

async function parentHandle(path: string, create: boolean): Promise<{ parent: FileSystemDirectoryHandle; name: string }> {
  const { root, parts } = await rootHandle(path)
  if (parts.length === 0) throw new Error("Cannot change the chosen folder itself")
  let parent = root
  for (let i = 0; i < parts.length - 1; i++) {
    parent = await parent.getDirectoryHandle(parts[i], { create })
  }
  return { parent, name: parts[parts.length - 1] }
}

async function rootHandle(path: string): Promise<{ root: FileSystemDirectoryHandle; parts: string[] }> {
  const rest = path.replace(/\\/g, "/").slice(PREFIX.length)
  const [id, ...parts] = rest.split("/").filter(Boolean)
  if (!id) throw new Error("Missing browser folder")
  let root = memory.get(id)
  if (!root) {
    root = await loadHandle(id)
    memory.set(id, root)
  }
  const permission = await (root as BrowsableDirectory).requestPermission({ mode: "readwrite" })
  if (permission !== "granted") throw new Error("Folder permission was not granted")
  return { root, parts: parts.slice(1) }
}

function database(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DB_NAME, 1)
    request.onupgradeneeded = () => request.result.createObjectStore(STORE)
    request.onsuccess = () => resolve(request.result)
    request.onerror = () => reject(request.error)
  })
}

async function saveHandle(id: string, handle: FileSystemDirectoryHandle): Promise<void> {
  const db = await database()
  await new Promise<void>((resolve, reject) => {
    const tx = db.transaction(STORE, "readwrite")
    tx.objectStore(STORE).put(handle, id)
    tx.oncomplete = () => resolve()
    tx.onerror = () => reject(tx.error)
  })
  db.close()
}

async function loadHandle(id: string): Promise<FileSystemDirectoryHandle> {
  const db = await database()
  const handle = await new Promise<FileSystemDirectoryHandle | undefined>((resolve, reject) => {
    const tx = db.transaction(STORE, "readonly")
    const request = tx.objectStore(STORE).get(id)
    request.onsuccess = () => resolve(request.result)
    request.onerror = () => reject(request.error)
  })
  db.close()
  if (!handle) throw new Error("That folder is no longer available in this browser. Choose it again.")
  return handle
}
