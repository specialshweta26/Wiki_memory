import { removeCsvRecords } from "@/lib/csv-records"
import { invoke } from "@tauri-apps/api/core"
import { load } from "@tauri-apps/plugin-store"
import { useWikiStore } from "@/stores/wiki-store"

/**
 * Raw-source passage index (Postgres + pgvector), see
 * src-tauri/src/commands/source_index.rs. Each ingested source's full text
 * is chunked, embedded and stored so chat can answer detailed questions
 * from the original document instead of only the wiki summary.
 */

export const DEFAULT_SOURCE_INDEX_URL = "postgres://localhost/llm_wiki"
const STORE_KEY = "sourceIndexConfig"

export interface SourceIndexConfig {
  enabled: boolean
  postgresUrl: string
  /** Extract the evidence-backed knowledge graph after each import. */
  knowledgeGraph?: boolean
  /** Describe figures with a vision model and index them as passages. */
  images?: boolean
  /** Optional hosted reranker over the fused search candidates. */
  reranker?: RerankerConfig | null
}

export type RerankerProvider = "cohere" | "jina" | "voyage" | "custom"

export interface RerankerConfig {
  enabled: boolean
  provider: RerankerProvider
  model?: string
  apiKey: string
  /** Required for "custom"; otherwise overrides the provider default. */
  endpoint?: string
}

export interface KnowledgeGraphStatus {
  entities: number
  facts: number
  sourcesBuilt: number
  sourcesIndexed: number
  progress: {
    state: "idle" | "running" | "done" | "error"
    currentSource: string | null
    sourcesDone: number
    sourcesTotal: number
    batchesDone: number
    batchesTotal: number
    errors: string[]
  }
  error?: string
}

export interface SourceIndexStatus {
  enabled: boolean
  connected: boolean
  documents: number
  chunks: number
  models: string[]
  unindexedSources: string[]
  error?: string
}

export interface SourceIndexOutcome {
  sourcePath: string
  status: "indexed" | "unchanged" | "empty" | "unsupported"
  chunks: number
}

export interface SourceIndexSummary {
  indexed: number
  unchanged: number
  skipped: number
  removed: number
  chunks: number
  errors: string[]
}

export function defaultSourceIndexConfig(): SourceIndexConfig {
  return { enabled: false, postgresUrl: DEFAULT_SOURCE_INDEX_URL, knowledgeGraph: false, images: false }
}

export async function loadSourceIndexConfig(): Promise<SourceIndexConfig> {
  const store = await load("app-state.json", { autoSave: true, defaults: {} })
  const saved = await store.get<SourceIndexConfig>(STORE_KEY)
  return { ...defaultSourceIndexConfig(), ...(saved ?? {}) }
}

/** Persist the config and apply it to the running backend immediately. */
export async function saveSourceIndexConfig(config: SourceIndexConfig): Promise<void> {
  const normalized = {
    enabled: config.enabled,
    postgresUrl: config.postgresUrl.trim(),
    knowledgeGraph: Boolean(config.knowledgeGraph),
    images: Boolean(config.images),
  }
  const store = await load("app-state.json", { autoSave: true, defaults: {} })
  await store.set(STORE_KEY, normalized)
  await store.save()
  await invoke("source_index_set_config", { config: normalized })
}

export function testSourceIndexConnection(postgresUrl: string): Promise<string> {
  return invoke<string>("source_index_test", { postgresUrl })
}

export function getSourceIndexStatus(projectPath: string): Promise<SourceIndexStatus> {
  const model = useWikiStore.getState().embeddingConfig.model || null
  return invoke<SourceIndexStatus>("source_index_status", { projectPath, embeddingModel: model })
}

function usableEmbeddingConfig() {
  const cfg = useWikiStore.getState().embeddingConfig
  return cfg.enabled && cfg.endpoint && cfg.model ? cfg : null
}

export async function indexWikiPages(projectPath: string, paths: string[]): Promise<void> {
  const wikiPaths = paths.filter((path) => path.replace(/\\/g, "/").includes("/wiki/") || path.startsWith("wiki/"))
  if (wikiPaths.length === 0) return
  const cfg = usableEmbeddingConfig()
  if (!cfg) return
  let config: SourceIndexConfig
  try {
    config = await loadSourceIndexConfig()
  } catch {
    return
  }
  if (!config.enabled || !config.postgresUrl.trim()) return
  await invoke("source_index_wiki_pages", { projectPath, paths: wikiPaths, cfg })
}

export function indexAllSources(projectPath: string, force = false): Promise<SourceIndexSummary> {
  const cfg = usableEmbeddingConfig()
  if (!cfg) return Promise.reject(new Error("Configure an embedding model in Settings → Embeddings first."))
  return invoke<SourceIndexSummary>("source_index_project", { projectPath, cfg, force })
}

/**
 * Index one source after ingest. Returns null when the index or embeddings
 * are not configured; never throws, because indexing is an enhancement and
 * must not fail an otherwise successful ingest.
 */
export async function indexSourceAfterIngest(
  projectPath: string,
  sourcePath: string,
): Promise<SourceIndexOutcome | { error: string } | null> {
  const cfg = usableEmbeddingConfig()
  if (!cfg) return null
  let config: SourceIndexConfig
  try {
    config = await loadSourceIndexConfig()
  } catch {
    return null
  }
  if (!config.enabled || !config.postgresUrl.trim()) return null
  try {
    const outcome = await invoke<SourceIndexOutcome>("source_index_document", { projectPath, sourcePath, cfg })
    const projectId = useWikiStore.getState().project?.id
    const indexed = outcome.status === "indexed" || outcome.status === "unchanged"
    if (projectId && indexed && config.knowledgeGraph) {
      // Graph extraction (and figure description first, when enabled) calls
      // the LLM many times for a large book; run it in the background so the
      // import finishes now.
      void invoke("kg_build_source", { projectId, projectPath, sourcePath }).catch((err) =>
        console.warn(`[knowledge-graph] build failed for "${sourcePath}":`, err instanceof Error ? err.message : err),
      )
    } else if (projectId && indexed && config.images) {
      void invoke("source_index_images", { projectId, projectPath, sourcePath, cfg }).catch((err) =>
        console.warn(`[figures] indexing failed for "${sourcePath}":`, err instanceof Error ? err.message : err),
      )
    }
    return outcome
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err)
    console.warn(`[source-index] indexing failed for "${sourcePath}": ${message}`)
    return { error: message }
  }
}

/** Remove a deleted source's chunks. Never throws. */
export interface SourceRevision {
  sourcePath: string
  revision: number
  effectiveFrom?: string | null
  recordedAt: string
  added: number
  retired: number
  kept: number
  changes: { addedSections?: string[]; removedSections?: string[]; changedSections?: string[] }
  current: boolean
}

/** Revision history (replaced passages are kept, like SCD Type 2 data). */
export function getSourceHistory(projectPath: string, sourcePath?: string): Promise<SourceRevision[]> {
  return invoke<SourceRevision[]>("source_history_cmd", { projectPath, sourcePath: sourcePath ?? null })
}

export function getKnowledgeGraphStatus(projectPath: string): Promise<KnowledgeGraphStatus> {
  return invoke<KnowledgeGraphStatus>("kg_status", { projectPath })
}

export function buildKnowledgeGraph(projectId: string, projectPath: string, force = false): Promise<void> {
  return invoke("kg_build", { projectId, projectPath, force })
}

export async function removeSourceFromIndex(projectPath: string, sourcePath: string): Promise<void> {
  // A CSV's rows were imported as records: they go with it.
  await removeCsvRecords(projectPath, sourcePath)
  try {
    await invoke("kg_remove_source", { projectPath, sourcePath })
  } catch (err) {
    console.warn(`[knowledge-graph] remove failed for "${sourcePath}":`, err instanceof Error ? err.message : err)
  }
  try {
    await invoke("source_index_remove", { projectPath, sourcePath })
  } catch (err) {
    console.warn(`[source-index] remove failed for "${sourcePath}":`, err instanceof Error ? err.message : err)
  }
}
