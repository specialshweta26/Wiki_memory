import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { Input } from "@/components/ui/input"
import { Button } from "@/components/ui/button"
import { Label } from "@/components/ui/label"
import { useWikiStore } from "@/stores/wiki-store"
import {
  DEFAULT_SOURCE_INDEX_URL,
  getSourceIndexStatus,
  indexAllSources,
  loadSourceIndexConfig,
  saveSourceIndexConfig,
  testSourceIndexConnection,
  type SourceIndexConfig,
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

  useEffect(() => {
    if (saved?.enabled) void refreshStatus()
  }, [saved, refreshStatus])

  const dirty = saved === null || saved.enabled !== config.enabled || saved.postgresUrl !== config.postgresUrl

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
