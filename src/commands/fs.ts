import { invoke } from "@tauri-apps/api/core"
import { cloudDelete, cloudExists, cloudList, cloudRead, cloudWrite, isCloudPath } from "@/lib/cloud-files"
import { browserDelete, browserExists, browserList, browserMkdir, browserRead, browserWrite, isBrowserPath } from "@/lib/browser-files"
import { localCopy, localDelete, localExists, localList, localMkdir, localRead, localReadBase64, localStat, localWrite } from "@/lib/local-files"
import type { FileNode, WikiProject } from "@/types/wiki"
import { ensureProjectId, upsertProjectInfo } from "@/lib/project-identity"
import { isAbsolutePath } from "@/lib/path-utils"

function useLocalDisk(path: string): boolean {
  return import.meta.env.MODE === "web" && isAbsolutePath(path) && !isCloudPath(path) && !isBrowserPath(path)
}

/** Raw shape returned by the Rust commands — id is attached client-side. */
interface RawProject {
  name: string
  path: string
}

export async function readFile(
  path: string,
  options?: { extractImages?: boolean },
): Promise<string> {
  if (isCloudPath(path)) return cloudRead(path)
  if (isBrowserPath(path)) return browserRead(path)
  if (useLocalDisk(path)) return localRead(path)
  return invoke<string>("read_file", {
    path,
    extractImages: options?.extractImages,
  })
}

export async function writeFile(path: string, contents: string): Promise<void> {
  if (isCloudPath(path)) return cloudWrite(path, contents)
  if (isBrowserPath(path)) return browserWrite(path, contents)
  if (useLocalDisk(path)) return localWrite(path, contents)
  assertAbsoluteFsPath("writeFile", path)
  return invoke<void>("write_file", { path, contents })
}

export async function writeFileBase64(path: string, base64: string): Promise<void> {
  assertAbsoluteFsPath("writeFileBase64", path)
  return invoke<void>("write_file_base64", { path, base64 })
}

export async function writeFileAtomic(path: string, contents: string): Promise<void> {
  if (isCloudPath(path)) return cloudWrite(path, contents)
  if (isBrowserPath(path)) return browserWrite(path, contents)
  if (useLocalDisk(path)) return localWrite(path, contents)
  assertAbsoluteFsPath("writeFileAtomic", path)
  return invoke<void>("write_file_atomic", { path, contents })
}

/**
 * List a directory tree. Dot-prefixed entries (`.claude`, `.env`,
 * `.llm-wiki`, …) are hidden by default; pass `includeHidden: true`
 * only for the `raw/sources` content area, where dotfolders are
 * legitimate user-added sources. See `entry_is_visible` in fs.rs.
 */
export interface ListDirectoryOptions {
  includeHidden?: boolean
  maxDepth?: number
}

// In-flight dedupe only: entries are removed when the request settles. Each
// caller receives its own tree copy when a request is actually shared, so
// accidental in-place mutations do not leak across concurrent waiters.
interface PendingListDirectory {
  request: Promise<FileNode[]>
  shared: boolean
}

const pendingListDirectory = new Map<string, PendingListDirectory>()

function cloneFileNodes(nodes: FileNode[]): FileNode[] {
  return nodes.map((node) => ({
    ...node,
    children: node.children ? cloneFileNodes(node.children) : node.children,
  }))
}

export async function listDirectory(
  path: string,
  includeHiddenOrOptions: boolean | ListDirectoryOptions = false,
): Promise<FileNode[]> {
  const options =
    typeof includeHiddenOrOptions === "boolean"
      ? { includeHidden: includeHiddenOrOptions }
      : includeHiddenOrOptions
  const includeHidden = options.includeHidden ?? false
  const maxDepth = options.maxDepth
  const requestKey = JSON.stringify([path, includeHidden, maxDepth ?? null])
  const pending = pendingListDirectory.get(requestKey)
  if (pending) {
    pending.shared = true
    return pending.request.then(cloneFileNodes)
  }

  if (isCloudPath(path)) return cloudList(path) as Promise<FileNode[]>
  if (isBrowserPath(path)) return browserList(path, includeHidden, maxDepth)
  if (useLocalDisk(path)) return localList(path, includeHidden, maxDepth)
  const request = invoke<FileNode[]>("list_directory", {
    path,
    includeHidden,
    maxDepth,
  }).finally(() => {
    pendingListDirectory.delete(requestKey)
  })
  const entry: PendingListDirectory = { request, shared: false }
  pendingListDirectory.set(requestKey, entry)
  return request.then((nodes) => (entry.shared ? cloneFileNodes(nodes) : nodes))
}

export async function copyFile(
  source: string,
  destination: string
): Promise<void> {
  if (useLocalDisk(source) || useLocalDisk(destination)) return localCopy(source, destination)
  return invoke("copy_file", { source, destination })
}

export async function copyDirectory(
  source: string,
  destination: string
): Promise<string[]> {
  return invoke<string[]>("copy_directory", { source, destination })
}

export async function preprocessFile(path: string): Promise<string> {
  return invoke<string>("preprocess_file", { path })
}

export async function deleteFile(path: string): Promise<void> {
  if (isCloudPath(path)) return cloudDelete(path)
  if (isBrowserPath(path)) return browserDelete(path)
  if (useLocalDisk(path)) return localDelete(path)
  return invoke("delete_file", { path })
}

export async function findRelatedWikiPages(
  projectPath: string,
  sourceName: string
): Promise<string[]> {
  return invoke<string[]>("find_related_wiki_pages", { projectPath, sourceName })
}

export async function createDirectory(path: string): Promise<void> {
  if (isCloudPath(path)) return cloudWrite(`${path.replace(/\/$/, "")}/.keep`, "")
  if (isBrowserPath(path)) return browserMkdir(path)
  if (useLocalDisk(path)) return localMkdir(path)
  assertAbsoluteFsPath("createDirectory", path)
  return invoke<void>("create_directory", { path })
}

export async function fileExists(path: string): Promise<boolean> {
  if (isCloudPath(path)) return cloudExists(path)
  if (isBrowserPath(path)) return browserExists(path)
  if (useLocalDisk(path)) return localExists(path)
  return invoke<boolean>("file_exists", { path })
}

export async function getFileModifiedTime(path: string): Promise<number> {
  return invoke<number>("get_file_modified_time", { path })
}

export async function getFileSize(path: string): Promise<number> {
  if (useLocalDisk(path)) return (await localStat(path)).size
  return invoke<number>("get_file_size", { path })
}

export async function getFileMd5(path: string): Promise<string> {
  return invoke<string>("get_file_md5", { path })
}

export interface FileHistoryEntry {
  id: string
  path: string
  timestamp: number
  author: string
  tool: string
  content: string
}

export interface FileHistoryStats {
  bytes: number
  files: number
  entries: number
}

export interface FileHistorySettings {
  enabled: boolean
  maxVersionsPerFile: number
}

export async function getFileHistorySettings(projectPath: string): Promise<FileHistorySettings> {
  return invoke<FileHistorySettings>("get_file_history_settings", { projectPath })
}

export async function setFileHistorySettings(
  projectPath: string,
  settings: FileHistorySettings,
): Promise<FileHistorySettings> {
  return invoke<FileHistorySettings>("set_file_history_settings", { projectPath, settings })
}

export async function getFileHistoryStats(projectPath: string): Promise<FileHistoryStats> {
  return invoke<FileHistoryStats>("get_file_history_stats", { projectPath })
}

export async function clearFileHistory(projectPath: string): Promise<void> {
  return invoke<void>("clear_file_history", { projectPath })
}

export async function listFileHistory(projectPath: string, filePath: string): Promise<FileHistoryEntry[]> {
  return invoke<FileHistoryEntry[]>("list_file_history", { projectPath, filePath })
}

export async function restoreFileHistory(projectPath: string, filePath: string, entryId: string): Promise<string> {
  return invoke<string>("restore_file_history", { projectPath, filePath, entryId })
}

export async function applyTextSelectionEdit(input: {
  projectPath: string
  filePath: string
  prefix: string
  selectedText: string
  suffix: string
  replacement: string
}): Promise<string> {
  return invoke<string>("apply_text_selection_edit", input)
}

export interface PageLinkEntry {
  title: string
  path?: string
  snippet?: string
}

export interface PageLinksResponse {
  outgoing: PageLinkEntry[]
  backlinks: PageLinkEntry[]
  missing: PageLinkEntry[]
}

export async function getPageLinks(projectPath: string, filePath: string): Promise<PageLinksResponse> {
  return invoke<PageLinksResponse>("get_page_links", { projectPath, filePath })
}

export async function createMissingWikiPage(
  projectPath: string,
  title: string,
  content?: string,
): Promise<string> {
  return invoke<string>("create_missing_wiki_page", { projectPath, title, content })
}

function assertAbsoluteFsPath(operation: string, path: string): void {
  if (!isAbsolutePath(path)) {
    throw new Error(`${operation} requires an absolute path: ${path}`)
  }
}

/** Mirror of `commands::fs::FileBase64` (Rust side). */
export interface FileBase64 {
  base64: string
  mimeType: string
}

/**
 * Read any file off disk as base64 + a guessed mime type. The
 * vision-caption pipeline uses this to pick up extracted images
 * without having to read them as UTF-8 strings (PNG bytes aren't
 * valid UTF-8 — `readFile` would corrupt them).
 */
export async function readFileAsBase64(path: string): Promise<FileBase64> {
  if (useLocalDisk(path)) return localReadBase64(path)
  return invoke<FileBase64>("read_file_as_base64", { path })
}

export async function createProject(
  name: string,
  path: string,
): Promise<WikiProject> {
  if (isBrowserPath(path)) {
    const projectPath = `${path.replace(/\/$/, "")}/${name}`
    await browserMkdir(projectPath)
    const id = await ensureProjectId(projectPath)
    await upsertProjectInfo(id, projectPath, name)
    return { id, name, path: projectPath }
  }
  if (useLocalDisk(path)) {
    const projectPath = `${path.replace(/\/$/, "")}/${name}`
    if (await localExists(projectPath)) throw new Error(`Directory already exists: '${projectPath}'`)
    await localMkdir(projectPath)
    for (const dir of ["raw/sources", "raw/assets", "wiki/entities", "wiki/concepts", "wiki/sources", "wiki/queries", "wiki/comparisons", "wiki/synthesis"]) {
      await localMkdir(`${projectPath}/${dir}`)
    }
    const id = await ensureProjectId(projectPath)
    await upsertProjectInfo(id, projectPath, name)
    return { id, name, path: projectPath }
  }
  if (isCloudPath(path)) {
    const id = await ensureProjectId(path)
    await upsertProjectInfo(id, path, name)
    return { id, name, path }
  }
  const raw = await invoke<RawProject>("create_project", { name, path })
  const id = await ensureProjectId(raw.path)
  await upsertProjectInfo(id, raw.path, raw.name)
  return { id, name: raw.name, path: raw.path }
}

export async function openProject(path: string): Promise<WikiProject> {
  if (useLocalDisk(path) || isCloudPath(path) || isBrowserPath(path)) {
    const name = path.split("/").filter(Boolean).pop() || "project"
    const id = await ensureProjectId(path)
    await upsertProjectInfo(id, path, name)
    return { id, name, path }
  }
  const raw = await invoke<RawProject>("open_project", { path })
  const id = await ensureProjectId(raw.path)
  await upsertProjectInfo(id, raw.path, raw.name)
  return { id, name: raw.name, path: raw.path }
}

export async function openProjectFolder(path: string): Promise<void> {
  return invoke<void>("open_project_folder", { path })
}

export async function openPathInProject(projectPath: string, targetPath: string): Promise<void> {
  return invoke<void>("open_path_in_project", { projectPath, targetPath })
}

export async function clipServerStatus(): Promise<string> {
  return invoke<string>("clip_server_status")
}

export async function apiServerStatus(): Promise<string> {
  return invoke<string>("api_server_status")
}

export async function apiServerReloadConfig(): Promise<string> {
  return invoke<string>("api_server_reload_config")
}

export async function mcpServerEntryPath(): Promise<string> {
  return invoke<string>("mcp_server_entry_path")
}
