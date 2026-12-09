/**
 * Ingest queue for the hosted web app. Same exports as `@/lib/ingest-queue`
 * (swapped in by the `server` build), but the server owns the queue and its
 * workers build the wiki, so imports keep running after the tab closes and
 * every member of the project sees the same progress.
 * See plans/multi-user-collaboration.md (phase 2).
 */
import { listen } from "@tauri-apps/api/event"
import { serverJson } from "@/web/shims/server"

export interface IngestTask {
  id: string
  projectId: string
  sourcePath: string
  folderContext: string
  status: "pending" | "processing" | "done" | "failed" | "cancelled"
  addedAt: number
  error: string | null
  retryCount: number
  progress?: number
  /** Who queued it (shared projects). */
  queuedBy?: string
}

interface Summary {
  pending: number
  processing: number
  failed: number
  cancelled: number
  completed: number
  total: number
  paused: boolean
  userPaused: boolean
  blockedOnLlmConfig: boolean
}

const EMPTY: Summary = {
  pending: 0,
  processing: 0,
  failed: 0,
  cancelled: 0,
  completed: 0,
  total: 0,
  paused: false,
  userPaused: false,
  blockedOnLlmConfig: false,
}

let projectId = ""
let projectPath = ""
let queue: IngestTask[] = []
let summary: Summary = EMPTY
let poll: ReturnType<typeof setInterval> | null = null
let unlisten: (() => void) | null = null
let refreshSequence = 0
let appliedSequence = 0
const listeners = new Set<(tasks: readonly IngestTask[]) => void>()

function notify() {
  const snapshot = queue.map((t) => ({ ...t }))
  for (const listener of listeners) {
    try {
      listener(snapshot)
    } catch (err) {
      console.warn("[Ingest Queue] subscriber failed:", err)
    }
  }
}

async function refresh(): Promise<void> {
  if (!projectPath) return
  const path = projectPath
  const sequence = ++refreshSequence
  try {
    const body = await serverJson<{ tasks: IngestTask[]; summary: Summary }>(`/api/v1/ingest?projectPath=${encodeURIComponent(path)}`)
    if (path !== projectPath || sequence <= appliedSequence) return
    appliedSequence = sequence
    queue = body.tasks
    summary = body.summary
    notify()
  } catch (err) {
    console.warn("[Ingest Queue] refresh failed:", err)
  }
}

async function post(action: string, extra: Record<string, unknown> = {}, path = projectPath, id = projectId) {
  const body = await serverJson<{ ids?: string[]; changed?: number }>("/api/v1/ingest", {
    method: "POST",
    body: JSON.stringify({ action, projectId: id, projectPath: path, ...extra }),
  })
  if (path === projectPath) await refresh()
  return body
}

export function subscribeIngestQueue(listener: (tasks: readonly IngestTask[]) => void): () => void {
  listeners.add(listener)
  listener(queue.map((t) => ({ ...t })))
  return () => listeners.delete(listener)
}

/** Open a project's queue: load it and follow changes from the server. */
export async function restoreQueue(id: string, path: string): Promise<void> {
  appliedSequence = refreshSequence
  projectId = id
  projectPath = path
  queue = []
  summary = EMPTY
  notify()
  await refresh()
  if (!unlisten) {
    unlisten = await listen("ingest-queue-changed", (event) => {
      const payload = event.payload as { projectId?: string } | undefined
      if (!payload?.projectId || payload.projectId === projectId) void refresh()
    })
  }
  // Safety net if an event is missed.
  if (poll) clearInterval(poll)
  poll = setInterval(() => {
    if (queue.some((t) => t.status === "pending" || t.status === "processing")) void refresh()
  }, 10_000)
}

/** Leaving a project: stop following it. The server keeps working. */
export async function pauseQueue(): Promise<void> {
  if (poll) clearInterval(poll)
  poll = null
  projectId = ""
  projectPath = ""
  queue = []
  summary = EMPTY
  notify()
}

export function clearQueueState(): void {
  void pauseQueue()
}

export function getQueue(): readonly IngestTask[] {
  return queue
}

export function getQueueSummary(): Summary {
  return summary
}

export async function enqueueIngest(id: string, sourcePath: string, folderContext = ""): Promise<string> {
  const body = await post("enqueue", { files: [{ sourcePath, folderContext }] }, projectPath, id)
  return body.ids?.[0] ?? ""
}

export async function enqueueBatch(id: string, files: Array<{ sourcePath: string; folderContext: string }>): Promise<string[]> {
  if (files.length === 0) return []
  return (await post("enqueue", { files }, projectPath, id)).ids ?? []
}

export async function enqueueInactiveProjectBatch(
  id: string,
  path: string,
  files: Array<{ sourcePath: string; folderContext: string }>,
): Promise<string[]> {
  if (files.length === 0) return []
  return (await post("enqueue", { files }, path, id)).ids ?? []
}

export async function discardTasksForSources(sourcePaths: readonly string[]): Promise<number> {
  return (await post("discardSources", { sources: sourcePaths })).changed ?? 0
}

export async function discardInactiveProjectTasksForSources(id: string, path: string, sourcePaths: readonly string[]): Promise<number> {
  return (await post("discardSources", { sources: sourcePaths }, path, id)).changed ?? 0
}

export async function retryTask(taskId: string): Promise<void> {
  await post("retry", { ids: [taskId] })
}

export async function retryTasks(taskIds: readonly string[]): Promise<number> {
  return (await post("retry", { ids: taskIds })).changed ?? 0
}

export async function retryAllFailedTasks(): Promise<number> {
  return retryTasks(queue.filter((t) => t.status === "failed").map((t) => t.id))
}

export async function retryAllStoppedTasks(): Promise<number> {
  return (await post("retryStopped")).changed ?? 0
}

export async function cancelTask(taskId: string): Promise<void> {
  await post("cancel", { ids: [taskId] })
}

export async function cancelTasks(taskIds: readonly string[]): Promise<number> {
  return (await post("cancel", { ids: taskIds })).changed ?? 0
}

export async function cancelAllTasks(): Promise<number> {
  return (await post("cancelAll")).changed ?? 0
}

export async function removeTasks(taskIds: readonly string[]): Promise<number> {
  return (await post("remove", { ids: taskIds })).changed ?? 0
}

export async function removeTask(taskId: string): Promise<boolean> {
  return (await removeTasks([taskId])) > 0
}

export async function clearCompletedTasks(): Promise<void> {
  await post("clearCompleted")
}

export async function movePendingTask(taskId: string, direction: "up" | "down"): Promise<boolean> {
  return ((await post("move", { ids: [taskId], direction })).changed ?? 0) > 0
}

export function pauseProcessing(): void {
  void post("pause")
}

export function resumeProcessing(): void {
  void post("resume")
}

export function isQueuePaused(): boolean {
  return summary.paused
}

/** Server workers set their own concurrency; the browser setting is ignored. */
export function setIngestWorkerLimit(_limit: number): void {}

export function getIngestWorkerLimit(): number {
  return 1
}

/** Processing happens on the server, so the browser never holds a run. */
export function hasActiveRun(taskId: string): boolean {
  return queue.some((t) => t.id === taskId && t.status === "processing")
}

export function retainQueuedSelection(selected: Set<string>, tasks: readonly IngestTask[]): Set<string> {
  const live = new Set(tasks.map((task) => task.id))
  const next = new Set([...selected].filter((id) => live.has(id)))
  return next.size === selected.size ? selected : next
}
