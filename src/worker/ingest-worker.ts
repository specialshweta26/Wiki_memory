/**
 * Server-side wiki building. Claims ingest jobs from llm-wiki-server and runs
 * the same `autoIngest` the desktop app runs, acting as the user who queued
 * each job. Start with: node dist-worker/ingest-worker.js
 * See plans/multi-user-collaboration.md (phase 2).
 */
import { autoIngest } from "@/lib/ingest"
import { deleteSourceFiles } from "@/lib/source-lifecycle"
import { useWikiStore } from "@/stores/wiki-store"
import { serverCall, setActingUser, SERVER_URL, WORKER_TOKEN } from "./shims/runtime"
import { load, resetStoreCache } from "./shims/store"
import { invoke } from "./shims/core"

interface Job {
  id: string
  projectId: string
  projectPath: string
  userId: string
  sourcePath: string
  folderContext: string
  /** `ingest` (default) or `delete`: remove what was built from a source that is gone. */
  kind?: string
}

const WORKER_ID = `${process.env.HOSTNAME || "worker"}-${process.pid}`
const IDLE_MS = Number(process.env.LLM_WIKI_WORKER_IDLE_MS || 3000)

async function hydrateSettings(job: Job) {
  resetStoreCache()
  const store = await load("app-state.json")
  const state = useWikiStore.getState() as unknown as Record<string, unknown> & {
    setLlmConfig?: (c: unknown) => void
    setEmbeddingConfig?: (c: unknown) => void
    setProject?: (p: unknown) => void
  }
  for (const key of ["llmConfig", "embeddingConfig", "searchApiConfig", "outputLanguage"]) {
    const value = await store.get(key)
    if (value !== undefined) useWikiStore.setState({ [key]: value } as never)
  }
  useWikiStore.setState({
    multimodalConfig: {
      ...useWikiStore.getInitialState().multimodalConfig,
      ...await store.get<Partial<ReturnType<typeof useWikiStore.getState>["multimodalConfig"]>>("multimodalConfig"),
    },
  })
  // PDFs: the server's own MinerU (LLM_WIKI_MINERU) while it is ready, else
  // PDFium. A person's desktop MinerU setting never applies on the server.
  let mineru: unknown = null
  try {
    mineru = (await serverCall<{ mineru?: unknown }>("/api/v1/worker/mineru", { body: {} })).mineru ?? null
  } catch {
    // an older server without the route: PDFium
  }
  const current = useWikiStore.getState() as unknown as { mineruConfig: Record<string, unknown> }
  useWikiStore.setState({ mineruConfig: mineru ?? { ...current.mineruConfig, enabled: false } } as never)
  void state
  useWikiStore.setState({ project: { id: job.projectId, name: job.projectPath.split("/").pop() || "project", path: job.projectPath } } as never)
}

async function runJob(job: Job) {
  setActingUser(job.userId)
  await hydrateSettings(job)
  const llmConfig = (useWikiStore.getState() as unknown as { llmConfig: Parameters<typeof autoIngest>[2] }).llmConfig
  // The proxy accepts the worker token as the model key.
  const config = { ...llmConfig, apiKey: WORKER_TOKEN }
  const controller = new AbortController()
  let progress = 0
  let reported = 0
  let heartbeatInFlight = false
  let finished = false
  async function sendHeartbeat() {
    if (heartbeatInFlight || finished || controller.signal.aborted) return
    heartbeatInFlight = true
    const percent = progress
    try {
      const state = await serverCall<{ cancelled?: boolean }>(`/api/v1/worker/jobs/${job.id}/heartbeat`, {
        body: { workerId: WORKER_ID, progress: percent > reported ? percent : undefined },
      })
      reported = percent
      if (state.cancelled) controller.abort()
    } catch {
      // the server may be restarting; keep going
      return
    } finally {
      heartbeatInFlight = false
    }
    if (progress > reported) void sendHeartbeat()
  }
  const heartbeat = setInterval(() => void sendHeartbeat(), 15_000)
  const onProgress = (percent: number) => {
    if (percent <= progress) return
    progress = percent
    void sendHeartbeat()
  }
  const written: string[] = []
  // Same as the desktop queue: autoIngest gets the absolute source path.
  const fullSourcePath = job.sourcePath.startsWith("/") ? job.sourcePath : `${job.projectPath.replace(/\/+$/, "")}/${job.sourcePath}`
  if (job.kind === "delete") {
    // A record removed upstream (source sync): its file is already gone; take
    // its wiki pages, passages and graph facts with it, as the app does.
    try {
      const result = await deleteSourceFiles(job.projectPath, [fullSourcePath], {
        fileAlreadyDeleted: true,
        logReason: "removed upstream (source sync)",
      })
      await serverCall(`/api/v1/worker/jobs/${job.id}/finish`, { body: { status: "done", writtenFiles: result.deletedWikiPaths } })
      console.log(`[worker] removed ${job.sourcePath} (${result.deletedWikiPaths.length} wiki pages)`)
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err)
      await serverCall(`/api/v1/worker/jobs/${job.id}/finish`, { body: { status: "failed", error: message, writtenFiles: [] } }).catch(() => undefined)
      console.error(`[worker] removing ${job.sourcePath} failed: ${message}`)
    } finally {
      finished = true
      clearInterval(heartbeat)
      setActingUser("")
    }
    return
  }
  try {
    // Extract the text once up front (the desktop app does this on import);
    // the passage index reads this cache for PDFs and Office files.
    try {
      await invoke("preprocess_file", { path: fullSourcePath })
    } catch (err) {
      console.warn(`[worker] preprocessing ${job.sourcePath} failed; ingest will read it directly:`, err instanceof Error ? err.message : err)
    }
    await autoIngest(job.projectPath, fullSourcePath, config, controller.signal, job.folderContext, (rel) => written.push(rel), { onProgress })
    await serverCall(`/api/v1/worker/jobs/${job.id}/finish`, { body: { status: "done", writtenFiles: written } })
    console.log(`[worker] done ${job.sourcePath} (${written.length} files)`)
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err)
    const status = controller.signal.aborted ? "cancelled" : "failed"
    await serverCall(`/api/v1/worker/jobs/${job.id}/finish`, { body: { status, error: message, writtenFiles: written } }).catch(() => undefined)
    console.error(`[worker] ${status} ${job.sourcePath}: ${message}`)
  } finally {
    finished = true
    clearInterval(heartbeat)
    setActingUser("")
  }
}

async function main() {
  if (!WORKER_TOKEN) throw new Error("LLM_WIKI_WORKER_TOKEN is required")
  console.log(`[worker] ${WORKER_ID} polling ${SERVER_URL}`)
  for (;;) {
    let job: Job | null = null
    try {
      setActingUser("")
      job = (await serverCall<{ job: Job | null }>("/api/v1/worker/claim", { body: { workerId: WORKER_ID } })).job
    } catch (err) {
      console.error("[worker] claim failed:", err instanceof Error ? err.message : err)
    }
    if (job) {
      await runJob(job)
    } else {
      await new Promise((r) => setTimeout(r, IDLE_MS))
    }
  }
}

void main()
