import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { invoke } from "@tauri-apps/api/core"
import { Pencil, Play, Plug, Trash2 } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useWikiStore } from "@/stores/wiki-store"
import { useAppDialog } from "@/stores/app-dialog-store"

/** A connector as the server returns it (src-tauri/src/server/connectors.rs). */
export interface ManagedConnector {
  id: string
  name: string
  kind: "folder" | "rest_api" | "sql_database"
  connector: string
  mode: "documents" | "messages" | "records"
  config: Record<string, unknown>
  scheduleMinutes: number
  enabled: boolean
  runRequested: boolean
  status: "idle" | "running" | "ok" | "failed"
  nextRunAt?: string
  lastRunAt?: string
  lastFinishedAt?: string
  lastError?: string
  lastSummary?: Record<string, number>
}

interface Draft {
  id?: string
  name: string
  kind: ManagedConnector["kind"]
  mode: ManagedConnector["mode"]
  scheduleMinutes: number
  enabled: boolean
  path: string
  restConfig: string
  /** SQL: the worker's environment variable holding the connection string. */
  sqlEnv: string
  /** SQL: comma-separated tables; empty for all. */
  sqlTables: string
  sqlSchema: string
}

export const SCHEDULES = [0, 60, 360, 1440] as const

export const REST_EXAMPLE = JSON.stringify(
  {
    client: { base_url: "https://api.github.com/repos/OWNER/REPO/", auth: { token: "env:GITHUB_TOKEN" } },
    resources: [{ name: "issues", endpoint: { path: "issues", params: { state: "all" } }, primary_key: "id", write_disposition: "merge" }],
    mapping: { title_column: "title", url_column: "html_url" },
  },
  null,
  2,
)

const emptyDraft = (): Draft => ({ name: "", kind: "folder", mode: "documents", scheduleMinutes: 0, enabled: true, path: "", restConfig: REST_EXAMPLE, sqlEnv: "", sqlTables: "", sqlSchema: "" })

/** The connector config the server stores, from the form; an error message when invalid. */
export function draftConfig(draft: Draft): { config: Record<string, unknown> } | { error: string } {
  if (draft.kind === "folder") return { config: { path: draft.path.trim() } }
  if (draft.kind === "sql_database") {
    const env = draft.sqlEnv.trim().replace(/^env:/, "")
    if (!/^[A-Za-z0-9_]+$/.test(env)) return { error: "name the environment variable that holds the connection string, e.g. CRM_DB_URL" }
    const tables = draft.sqlTables.split(",").map((t) => t.trim()).filter(Boolean)
    const config: Record<string, unknown> = { connection: `env:${env}` }
    if (tables.length) config.tables = tables
    if (draft.sqlSchema.trim()) config.schema = draft.sqlSchema.trim()
    return { config }
  }
  try {
    const parsed = JSON.parse(draft.restConfig) as unknown
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return { error: "config must be a JSON object" }
    return { config: parsed as Record<string, unknown> }
  } catch (err) {
    return { error: err instanceof Error ? err.message : String(err) }
  }
}

/**
 * Settings → Connectors (web app): sources a connector worker syncs into this
 * project on a schedule, through the same sync API as any dlt pipeline
 * (plans/dlt-integration.md, phase 2). Secrets stay in the worker's
 * environment, referred to as "env:NAME".
 */
export function ConnectorsSection() {
  const { t } = useTranslation()
  const dialog = useAppDialog()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const [connectors, setConnectors] = useState<ManagedConnector[]>([])
  const [draft, setDraft] = useState<Draft | null>(null)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      setConnectors(await invoke<ManagedConnector[]>("connector_list", { projectPath }))
      setError(null)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }, [projectPath])

  useEffect(() => {
    void refresh()
  }, [refresh])

  // Follow runs in progress.
  const busy = connectors.some((c) => c.status === "running" || c.runRequested)
  useEffect(() => {
    if (!busy) return
    const timer = window.setInterval(() => void refresh(), 4_000)
    return () => window.clearInterval(timer)
  }, [busy, refresh])

  const act = async (action: () => Promise<unknown>) => {
    try {
      await action()
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  const save = async () => {
    if (!projectPath || !draft) return
    const built = draftConfig(draft)
    if ("error" in built) {
      setError(built.error)
      return
    }
    await act(async () => {
      await invoke("connector_save", {
        projectPath,
        connector: {
          id: draft.id,
          name: draft.name,
          kind: draft.kind,
          mode: draft.mode,
          scheduleMinutes: draft.scheduleMinutes,
          enabled: draft.enabled,
          config: built.config,
        },
      })
      setDraft(null)
    })
  }

  const edit = (c: ManagedConnector) =>
    setDraft({
      id: c.id,
      name: c.name,
      kind: c.kind,
      mode: c.mode,
      scheduleMinutes: c.scheduleMinutes,
      enabled: c.enabled,
      path: typeof c.config.path === "string" ? c.config.path : "",
      restConfig: c.kind === "rest_api" ? JSON.stringify(c.config, null, 2) : REST_EXAMPLE,
      sqlEnv: typeof c.config.connection === "string" ? c.config.connection.replace(/^env:/, "") : "",
      sqlTables: Array.isArray(c.config.tables) ? c.config.tables.join(", ") : "",
      sqlSchema: typeof c.config.schema === "string" ? c.config.schema : "",
    })

  const remove = async (c: ManagedConnector) => {
    const ok = await dialog.confirm({ message: t("connectors.confirmDelete", { name: c.name }), confirmLabel: t("connectors.delete"), variant: "destructive" })
    if (ok && projectPath) await act(() => invoke("connector_delete", { projectPath, id: c.id }))
  }

  const scheduleLabel = (minutes: number) => t(`connectors.schedules.${minutes}`, { defaultValue: t("connectors.everyMinutes", { count: minutes }) })

  if (!projectPath) return null

  return (
    <div className="space-y-6">
      <div>
        <h2 className="text-lg font-semibold">{t("connectors.title")}</h2>
        <p className="mt-1 text-sm text-muted-foreground">{t("connectors.subtitle")}</p>
        <p className="mt-1 text-xs text-muted-foreground">{t("connectors.workerHint")}</p>
      </div>
      {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}

      {connectors.length === 0 && !draft && <p className="text-sm text-muted-foreground">{t("connectors.empty")}</p>}
      <ul className="space-y-2">
        {connectors.map((c) => (
          <li key={c.id} className="rounded-md border p-3 text-sm">
            <div className="flex items-start justify-between gap-2">
              <div className="min-w-0">
                <div className="flex items-center gap-2 font-medium">
                  <Plug className="h-4 w-4" />
                  {c.name}
                  <span className={`rounded-full px-2 py-0.5 text-[10px] ${c.status === "failed" ? "bg-destructive/15 text-destructive" : c.status === "ok" ? "bg-emerald-500/15 text-emerald-700 dark:text-emerald-300" : "bg-muted text-muted-foreground"}`}>
                    {c.runRequested && c.status !== "running" ? t("connectors.status.queued") : t(`connectors.status.${c.status}`)}
                  </span>
                  {!c.enabled && <span className="text-[10px] text-muted-foreground">{t("connectors.paused")}</span>}
                </div>
                <div className="mt-1 text-xs text-muted-foreground">
                  {t(`connectors.kinds.${c.kind}`)} · {t(`connectors.modes.${c.mode}`)} · {scheduleLabel(c.scheduleMinutes)} · <code>{c.connector}</code>
                </div>
                {c.lastFinishedAt && (
                  <div className="mt-1 text-xs text-muted-foreground">
                    {t("connectors.lastRun", { date: new Date(c.lastFinishedAt).toLocaleString() })}
                    {c.lastSummary &&
                      ` · ${["added", "updated", "unchanged", "deleted"]
                        .filter((k) => typeof c.lastSummary?.[k] === "number")
                        .map((k) => `${t(`connectors.summary.${k}`)} ${c.lastSummary?.[k]}`)
                        .join(", ")}`}
                  </div>
                )}
                {c.status === "failed" && c.lastError && <div className="mt-1 break-words text-xs text-destructive">{c.lastError}</div>}
              </div>
              <div className="flex shrink-0 items-center gap-1">
                <Button size="sm" variant="outline" className="h-7 text-xs" disabled={c.status === "running" || c.runRequested} onClick={() => void act(() => invoke("connector_run", { projectPath, id: c.id }))}>
                  <Play className="mr-1 h-3.5 w-3.5" />
                  {t("connectors.runNow")}
                </Button>
                <Button size="sm" variant="ghost" className="h-7 px-2" aria-label={t("connectors.edit")} onClick={() => edit(c)}>
                  <Pencil className="h-3.5 w-3.5" />
                </Button>
                <Button size="sm" variant="ghost" className="h-7 px-2 text-destructive" aria-label={t("connectors.delete")} onClick={() => void remove(c)}>
                  <Trash2 className="h-3.5 w-3.5" />
                </Button>
              </div>
            </div>
          </li>
        ))}
      </ul>

      {draft ? (
        <div className="space-y-3 rounded-md border p-3">
          <div className="grid gap-3 sm:grid-cols-2">
            <label className="text-xs">
              <span className="mb-1 block font-medium">{t("connectors.name")}</span>
              <Input value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} placeholder={t("connectors.namePlaceholder")} />
            </label>
            <label className="text-xs">
              <span className="mb-1 block font-medium">{t("connectors.kind")}</span>
              <select className="h-9 w-full rounded-md border bg-background px-2 text-sm" value={draft.kind} disabled={Boolean(draft.id)} onChange={(e) => {
                const kind = e.target.value as Draft["kind"]
                // A database's rows belong in the graph unless chosen otherwise.
                setDraft({ ...draft, kind, mode: kind === "sql_database" ? "records" : draft.mode })
              }}>
                <option value="folder">{t("connectors.kinds.folder")}</option>
                <option value="rest_api">{t("connectors.kinds.rest_api")}</option>
                <option value="sql_database">{t("connectors.kinds.sql_database")}</option>
              </select>
            </label>
            <label className="text-xs">
              <span className="mb-1 block font-medium">{t("connectors.mode")}</span>
              <select className="h-9 w-full rounded-md border bg-background px-2 text-sm" value={draft.mode} onChange={(e) => setDraft({ ...draft, mode: e.target.value as Draft["mode"] })}>
                <option value="documents">{t("connectors.modes.documents")}</option>
                <option value="messages">{t("connectors.modes.messages")}</option>
                <option value="records">{t("connectors.modes.records")}</option>
              </select>
            </label>
            <label className="text-xs">
              <span className="mb-1 block font-medium">{t("connectors.schedule")}</span>
              <select className="h-9 w-full rounded-md border bg-background px-2 text-sm" value={draft.scheduleMinutes} onChange={(e) => setDraft({ ...draft, scheduleMinutes: Number(e.target.value) })}>
                {SCHEDULES.map((m) => (
                  <option key={m} value={m}>
                    {scheduleLabel(m)}
                  </option>
                ))}
              </select>
            </label>
          </div>
          {draft.kind === "folder" ? (
            <label className="block text-xs">
              <span className="mb-1 block font-medium">{t("connectors.folderPath")}</span>
              <Input value={draft.path} onChange={(e) => setDraft({ ...draft, path: e.target.value })} placeholder="/srv/shared/handbook" />
              <span className="mt-1 block text-muted-foreground">{t("connectors.folderHint")}</span>
            </label>
          ) : draft.kind === "sql_database" ? (
            <div className="grid gap-3 sm:grid-cols-2">
              <label className="block text-xs sm:col-span-2">
                <span className="mb-1 block font-medium">{t("connectors.sqlEnv")}</span>
                <Input value={draft.sqlEnv} onChange={(e) => setDraft({ ...draft, sqlEnv: e.target.value })} placeholder="CRM_DB_URL" spellCheck={false} />
                <span className="mt-1 block text-muted-foreground">{t("connectors.sqlEnvHint")}</span>
              </label>
              <label className="block text-xs">
                <span className="mb-1 block font-medium">{t("connectors.sqlTables")}</span>
                <Input value={draft.sqlTables} onChange={(e) => setDraft({ ...draft, sqlTables: e.target.value })} placeholder="customers, orders" spellCheck={false} />
                <span className="mt-1 block text-muted-foreground">{t("connectors.sqlTablesHint")}</span>
              </label>
              <label className="block text-xs">
                <span className="mb-1 block font-medium">{t("connectors.sqlSchema")}</span>
                <Input value={draft.sqlSchema} onChange={(e) => setDraft({ ...draft, sqlSchema: e.target.value })} placeholder="public" spellCheck={false} />
              </label>
            </div>
          ) : (
            <label className="block text-xs">
              <span className="mb-1 block font-medium">{t("connectors.restConfig")}</span>
              <textarea className="h-48 w-full rounded-md border bg-background p-2 font-mono text-xs" value={draft.restConfig} onChange={(e) => setDraft({ ...draft, restConfig: e.target.value })} spellCheck={false} />
              <span className="mt-1 block text-muted-foreground">{t("connectors.restHint")}</span>
            </label>
          )}
          <label className="flex items-center gap-2 text-xs">
            <input type="checkbox" checked={draft.enabled} onChange={(e) => setDraft({ ...draft, enabled: e.target.checked })} />
            {t("connectors.enabled")}
          </label>
          <div className="flex gap-2">
            <Button size="sm" onClick={() => void save()} disabled={!draft.name.trim()}>
              {t("connectors.save")}
            </Button>
            <Button size="sm" variant="ghost" onClick={() => setDraft(null)}>
              {t("connectors.cancel")}
            </Button>
          </div>
        </div>
      ) : (
        <Button size="sm" variant="outline" onClick={() => setDraft(emptyDraft())}>
          <Plug className="mr-1 h-4 w-4" />
          {t("connectors.add")}
        </Button>
      )}
    </div>
  )
}
