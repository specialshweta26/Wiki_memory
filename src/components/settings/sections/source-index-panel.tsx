import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { Input } from "@/components/ui/input"
import { Button } from "@/components/ui/button"
import { Label } from "@/components/ui/label"
import { useWikiStore } from "@/stores/wiki-store"
import {
  DEFAULT_SOURCE_INDEX_URL,
  buildKnowledgeGraph,
  getKnowledgeGraphStatus,
  getSourceHistory,
  getSourceIndexStatus,
  indexAllSources,
  loadSourceIndexConfig,
  saveSourceIndexConfig,
  testSourceIndexConnection,
  type KnowledgeGraphStatus,
  type RerankerProvider,
  type SourceIndexConfig,
  type SourceRevision,
  type SourceIndexStatus,
} from "@/lib/source-index"

type Message = { kind: "ok" | "error"; text: string } | null

/**
 * Settings for the raw-source passage index (Postgres + pgvector). Saved
 * directly to the app store and applied to the backend on Save, separate
 * from the embedding draft above, because indexing reads the saved
 * embedding config.
 */
export function SourceIndexPanel() {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const projectId = useWikiStore((s) => s.project?.id ?? null)
  const [graph, setGraph] = useState<KnowledgeGraphStatus | null>(null)
  const [history, setHistory] = useState<SourceRevision[]>([])
  const embeddingReady = useWikiStore((s) => {
    const cfg = s.embeddingConfig
    return Boolean(cfg.enabled && cfg.endpoint && cfg.model)
  })
  const [config, setConfig] = useState<SourceIndexConfig>({ enabled: false, postgresUrl: DEFAULT_SOURCE_INDEX_URL })
  const [saved, setSaved] = useState<SourceIndexConfig | null>(null)
  const [status, setStatus] = useState<SourceIndexStatus | null>(null)
  const [busy, setBusy] = useState<"save" | "test" | "index" | null>(null)
  const [message, setMessage] = useState<Message>(null)

  const refreshStatus = useCallback(async () => {
    if (!projectPath) return
    try {
      setStatus(await getSourceIndexStatus(projectPath))
    } catch (err) {
      setStatus(null)
      setMessage({ kind: "error", text: err instanceof Error ? err.message : String(err) })
    }
  }, [projectPath])

  useEffect(() => {
    loadSourceIndexConfig()
      .then((loaded) => {
        setConfig(loaded)
        setSaved(loaded)
      })
      .catch(() => {})
  }, [])

  const refreshGraph = useCallback(async () => {
    if (!projectPath) return
    try {
      setGraph(await getKnowledgeGraphStatus(projectPath))
    } catch {
      setGraph(null)
    }
  }, [projectPath])

  useEffect(() => {
    if (saved?.enabled) {
      void refreshStatus()
      void refreshGraph()
      if (projectPath) getSourceHistory(projectPath).then(setHistory).catch(() => setHistory([]))
    }
  }, [saved, refreshStatus, refreshGraph, projectPath])

  // Poll while a background graph build is running.
  useEffect(() => {
    if (graph?.progress.state !== "running") return
    const timer = window.setInterval(() => void refreshGraph(), 3000)
    return () => window.clearInterval(timer)
  }, [graph?.progress.state, refreshGraph])

  const dirty =
    saved === null ||
    saved.enabled !== config.enabled ||
    saved.postgresUrl !== config.postgresUrl ||
    Boolean(saved.knowledgeGraph) !== Boolean(config.knowledgeGraph) ||
    Boolean(saved.images) !== Boolean(config.images) ||
    JSON.stringify(saved.reranker ?? null) !== JSON.stringify(config.reranker ?? null)

  async function run<T>(kind: "save" | "test" | "index", action: () => Promise<T>, done: (value: T) => Message) {
    setBusy(kind)
    setMessage(null)
    try {
      setMessage(done(await action()))
    } catch (err) {
      setMessage({ kind: "error", text: err instanceof Error ? err.message : String(err) })
    } finally {
      setBusy(null)
    }
  }

  return (
    <div className="space-y-3 rounded-md border p-4">
      <div className="flex items-start justify-between gap-3">
        <div>
          <div className="text-sm font-medium">{t("settings.sections.embedding.sourceIndexTitle")}</div>
          <p className="mt-1 text-xs text-muted-foreground">{t("settings.sections.embedding.sourceIndexHint")}</p>
        </div>
        <button
          type="button"
          role="switch"
          aria-checked={config.enabled}
          aria-label={t("settings.sections.embedding.sourceIndexTitle")}
          onClick={() => setConfig((c) => ({ ...c, enabled: !c.enabled }))}
          className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full border transition-colors ${
            config.enabled ? "border-primary bg-primary" : "border-muted-foreground/30 bg-muted-foreground/20"
          }`}
        >
          <span
            className={`inline-block h-4 w-4 rounded-full bg-background shadow transition-transform ${
              config.enabled ? "translate-x-4" : "translate-x-0.5"
            }`}
          />
        </button>
      </div>

      <div className="space-y-2">
        <Label>{t("settings.sections.embedding.sourceIndexUrl")}</Label>
        <Input
          value={config.postgresUrl}
          placeholder={DEFAULT_SOURCE_INDEX_URL}
          onChange={(e) => setConfig((c) => ({ ...c, postgresUrl: e.target.value }))}
        />
        <p className="text-xs text-muted-foreground">{t("settings.sections.embedding.sourceIndexUrlHint")}</p>
      </div>

      {!embeddingReady && (
        <p className="text-xs text-amber-600 dark:text-amber-400">{t("settings.sections.embedding.sourceIndexNeedsEmbedding")}</p>
      )}

      <div className="flex flex-wrap gap-2">
        <Button
          size="sm"
          disabled={busy !== null || !dirty}
          onClick={() =>
            run("save", async () => {
              await saveSourceIndexConfig(config)
              setSaved({ ...config, postgresUrl: config.postgresUrl.trim() })
            }, () => ({ kind: "ok", text: t("settings.sections.embedding.sourceIndexSaved") }))
          }
        >
          {t("settings.sections.embedding.sourceIndexSave")}
        </Button>
        <Button
          size="sm"
          variant="outline"
          disabled={busy !== null || !config.postgresUrl.trim()}
          onClick={() => run("test", () => testSourceIndexConnection(config.postgresUrl), (text) => ({ kind: "ok", text }))}
        >
          {busy === "test" ? t("settings.sections.embedding.sourceIndexTesting") : t("settings.sections.embedding.sourceIndexTest")}
        </Button>
        <Button
          size="sm"
          variant="outline"
          disabled={busy !== null || !projectPath || !saved?.enabled || dirty || !embeddingReady}
          onClick={() =>
            run("index", async () => {
              const summary = await indexAllSources(projectPath!)
              await refreshStatus()
              return summary
            }, (summary) => ({
              kind: summary.errors.length > 0 ? "error" : "ok",
              text: t("settings.sections.embedding.sourceIndexDone", {
                indexed: summary.indexed,
                unchanged: summary.unchanged,
                removed: summary.removed,
                chunks: summary.chunks,
              }) + (summary.errors.length > 0 ? `\n${summary.errors.join("\n")}` : ""),
            }))
          }
        >
          {busy === "index" ? t("settings.sections.embedding.sourceIndexIndexing") : t("settings.sections.embedding.sourceIndexBuild")}
        </Button>
      </div>

      {saved?.enabled && status && (
        <div className="text-xs text-muted-foreground">
          {status.connected
            ? t("settings.sections.embedding.sourceIndexStatus", {
                documents: status.documents,
                chunks: status.chunks,
                pending: status.unindexedSources.length,
              })
            : status.error}
          {status.models.length > 0 && ` · ${status.models.join(", ")}`}
        </div>
      )}

      {saved?.enabled && (
        <div className="space-y-2 rounded-md border border-dashed p-3">
          <div className="text-sm font-medium">{t("settings.sections.embedding.kgTitle")}</div>
          <p className="text-xs text-muted-foreground">{t("settings.sections.embedding.kgHint")}</p>
          <label className="flex items-center gap-2 text-xs">
            <input
              type="checkbox"
              checked={Boolean(config.knowledgeGraph)}
              onChange={(e) => setConfig((c) => ({ ...c, knowledgeGraph: e.target.checked }))}
            />
            {t("settings.sections.embedding.kgAuto")}
          </label>
          <label className="flex items-center gap-2 text-xs">
            <input
              type="checkbox"
              checked={Boolean(config.images)}
              onChange={(e) => setConfig((c) => ({ ...c, images: e.target.checked }))}
            />
            {t("settings.sections.embedding.kgImages")}
          </label>
          <div className="space-y-1.5 border-t pt-2">
            <label className="flex items-center gap-2 text-xs font-medium">
              <input
                type="checkbox"
                checked={Boolean(config.reranker?.enabled)}
                onChange={(e) =>
                  setConfig((c) => ({
                    ...c,
                    reranker: { provider: "cohere", apiKey: "", ...c.reranker, enabled: e.target.checked },
                  }))
                }
              />
              {t("settings.sections.embedding.rerankTitle")}
            </label>
            <p className="text-xs text-muted-foreground">{t("settings.sections.embedding.rerankHint")}</p>
            {config.reranker?.enabled && (
              <div className="grid grid-cols-2 gap-2">
                <select
                  className="h-8 rounded-md border bg-background px-2 text-xs"
                  value={config.reranker.provider}
                  onChange={(e) =>
                    setConfig((c) => ({ ...c, reranker: { ...c.reranker!, provider: e.target.value as RerankerProvider } }))
                  }
                >
                  <option value="cohere">Cohere</option>
                  <option value="jina">Jina</option>
                  <option value="voyage">Voyage</option>
                  <option value="custom">{t("settings.sections.embedding.rerankCustom")}</option>
                </select>
                <Input
                  className="h-8 text-xs"
                  placeholder={t("settings.sections.embedding.rerankModel")}
                  value={config.reranker.model ?? ""}
                  onChange={(e) => setConfig((c) => ({ ...c, reranker: { ...c.reranker!, model: e.target.value } }))}
                />
                <Input
                  className="h-8 text-xs"
                  type="password"
                  placeholder={t("settings.sections.embedding.rerankKey")}
                  value={config.reranker.apiKey}
                  onChange={(e) => setConfig((c) => ({ ...c, reranker: { ...c.reranker!, apiKey: e.target.value } }))}
                />
                <Input
                  className="h-8 text-xs"
                  placeholder={t("settings.sections.embedding.rerankEndpoint")}
                  value={config.reranker.endpoint ?? ""}
                  onChange={(e) => setConfig((c) => ({ ...c, reranker: { ...c.reranker!, endpoint: e.target.value } }))}
                />
              </div>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              size="sm"
              variant="outline"
              disabled={busy !== null || !projectId || !projectPath || graph?.progress.state === "running"}
              onClick={() =>
                run("index", async () => {
                  await buildKnowledgeGraph(projectId!, projectPath!)
                  await refreshGraph()
                }, () => ({ kind: "ok", text: t("settings.sections.embedding.kgStarted") }))
              }
            >
              {graph?.progress.state === "running" ? t("settings.sections.embedding.kgBuilding") : t("settings.sections.embedding.kgBuild")}
            </Button>
            {graph && (
              <span className="text-xs text-muted-foreground">
                {t("settings.sections.embedding.kgStatus", {
                  entities: graph.entities,
                  facts: graph.facts,
                  built: graph.sourcesBuilt,
                  indexed: graph.sourcesIndexed,
                })}
                {graph.progress.state === "running" &&
                  ` · ${t("settings.sections.embedding.kgProgress", {
                    done: graph.progress.batchesDone,
                    total: graph.progress.batchesTotal,
                    source: graph.progress.currentSource ?? "",
                  })}`}
              </span>
            )}
          </div>
          {graph && graph.progress.errors.length > 0 && (
            <pre className="max-h-24 overflow-auto whitespace-pre-wrap rounded bg-muted/50 p-2 text-[11px] text-destructive">
              {graph.progress.errors.join("\n")}
            </pre>
          )}
        </div>
      )}

      {saved?.enabled && history.length > 0 && (
        <div className="space-y-1.5 rounded-md border border-dashed p-3">
          <div className="text-sm font-medium">{t("settings.sections.embedding.historyTitle")}</div>
          <p className="text-xs text-muted-foreground">{t("settings.sections.embedding.historyHint")}</p>
          <div className="max-h-56 space-y-1.5 overflow-auto text-xs">
            {history.map((rev) => {
              const sections = [
                ...(rev.changes.changedSections ?? []).map((s) => `~ ${s}`),
                ...(rev.changes.addedSections ?? []).map((s) => `+ ${s}`),
                ...(rev.changes.removedSections ?? []).map((s) => `− ${s}`),
              ]
              return (
                <div key={`${rev.sourcePath}-${rev.revision}`} className="rounded bg-muted/40 px-2 py-1">
                  <div className="flex flex-wrap items-center gap-x-2">
                    <span className="font-medium">{rev.sourcePath.split("/").pop()}</span>
                    <span>{t("settings.sections.embedding.historyRevision", { revision: rev.revision })}</span>
                    {rev.current && <span className="rounded bg-primary/15 px-1 text-[10px] text-primary">{t("settings.sections.embedding.historyCurrent")}</span>}
                    <span className="text-muted-foreground">
                      {rev.effectiveFrom ? t("settings.sections.embedding.historyEffective", { date: rev.effectiveFrom }) : ""} · {rev.recordedAt}
                    </span>
                  </div>
                  <div className="text-muted-foreground">
                    {t("settings.sections.embedding.historyCounts", { added: rev.added, retired: rev.retired, kept: rev.kept })}
                  </div>
                  {sections.length > 0 && <div className="truncate" title={sections.join("\n")}>{sections.slice(0, 4).join(" · ")}</div>}
                </div>
              )
            })}
          </div>
        </div>
      )}

      {message && (
        <div
          className={`whitespace-pre-wrap rounded-md border px-3 py-2 text-xs ${
            message.kind === "ok"
              ? "border-emerald-500/40 bg-emerald-500/5 text-emerald-700 dark:text-emerald-400"
              : "border-destructive/40 bg-destructive/5 text-destructive"
          }`}
        >
          {message.text}
        </div>
      )}
    </div>
  )
}
