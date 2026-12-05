import { useCallback, useEffect, useMemo, useState } from "react"
import { useTranslation } from "react-i18next"
import { invoke } from "@tauri-apps/api/core"
import { ArrowLeft, CheckCircle2, ChevronRight, Folder, FileText, Loader2, Pencil, Play, Plug, RefreshCw, Search, Trash2, TriangleAlert } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useWikiStore } from "@/stores/wiki-store"
import { useAppDialog } from "@/stores/app-dialog-store"
import {
  applySuggestions,
  buildPayload,
  byCategory,
  fieldVisible,
  initialConfig,
  migrateLegacy,
  recordsForTables,
  type Catalog,
  type Config,
  type Discovery,
  type FieldSpec,
  type KindSpec,
  type Mode,
  type TableRecords,
} from "@/lib/connector-form"

/** A connector as the server returns it (src-tauri/src/server/connectors.rs). */
export interface ManagedConnector {
  id: string
  name: string
  kind: string
  connector: string
  mode: Mode
  config: Config
  scheduleMinutes: number
  enabled: boolean
  runRequested: boolean
  status: "idle" | "running" | "ok" | "failed"
  nextRunAt?: string
  lastRunAt?: string
  lastFinishedAt?: string
  lastError?: string
  lastSummary?: Record<string, number>
  secretsSaved: string[]
}

interface Draft {
  id?: string
  name: string
  kind: KindSpec
  mode: Mode
  scheduleMinutes: number
  enabled: boolean
  config: Config
  /** Secret fields typed in this form (empty keeps the saved value). */
  secrets: Record<string, string>
  secretsSaved: string[]
}

interface ProbeState {
  action: string
  busy: boolean
  ok?: boolean
  message?: string
}

export const SCHEDULES = [0, 60, 360, 1440] as const

type ProbeAnswer = { status: string; result?: Record<string, unknown> | null; error?: string | null }

/** Ask the connector runner a quick question and wait for its answer. */
export async function runProbe(
  projectPath: string,
  probe: { kind: string; action: string; config: Config; secrets: Record<string, string>; connectorId?: string },
  wait: (ms: number) => Promise<void> = (ms) => new Promise((r) => setTimeout(r, ms)),
): Promise<ProbeAnswer> {
  const { id } = await invoke<{ id: string }>("connector_probe", { projectPath, probe })
  for (let i = 0; i < 150; i++) {
    await wait(i < 10 ? 300 : 700)
    const state = await invoke<ProbeAnswer>("connector_probe_result", { projectPath, id })
    if (state.status !== "pending" && state.status !== "running") return state
  }
  return { status: "timeout", error: "No answer from the connector runner." }
}

/**
 * Settings → Connectors: sources synced into this project on a schedule.
 * Every form is built from the catalog the connector runner publishes, so a
 * kind a developer adds (llmwiki.connectors.register_connector) shows up
 * here with its own fields. See plans/in-app-connectors.md.
 */
export function ConnectorsSection() {
  const { t } = useTranslation()
  const dialog = useAppDialog()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const [connectors, setConnectors] = useState<ManagedConnector[]>([])
  const [catalog, setCatalog] = useState<Catalog | null>(null)
  const [picking, setPicking] = useState(false)
  const [draft, setDraft] = useState<Draft | null>(null)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      const [list, cat] = await Promise.all([
        invoke<ManagedConnector[]>("connector_list", { projectPath }),
        invoke<Catalog>("connector_catalog", { projectPath }).catch(() => null),
      ])
      setConnectors(list)
      if (cat) setCatalog(cat)
      setError(null)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }, [projectPath])

  useEffect(() => {
    void refresh()
  }, [refresh])

  // Follow runs in progress, and a runner that is starting.
  const busy = connectors.some((c) => c.status === "running" || c.runRequested) || (catalog !== null && !catalog.online)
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

  const kindOf = (id: string) => catalog?.kinds.find((k) => k.id === id)

  const start = (kind: KindSpec) => {
    setPicking(false)
    setError(null)
    setDraft({ name: "", kind, mode: kind.defaultMode, scheduleMinutes: 0, enabled: true, config: initialConfig(kind), secrets: {}, secretsSaved: [] })
  }

  const edit = (c: ManagedConnector) => {
    const kind = kindOf(c.kind)
    if (!kind) {
      setError(t("connectors.kindOffline", { kind: c.kind }))
      return
    }
    setError(null)
    setDraft({
      id: c.id,
      name: c.name,
      kind,
      mode: c.mode,
      scheduleMinutes: c.scheduleMinutes,
      enabled: c.enabled,
      config: migrateLegacy(c.kind, { ...initialConfig(kind), ...c.config }),
      secrets: {},
      secretsSaved: c.secretsSaved ?? [],
    })
  }

  const save = async () => {
    if (!projectPath || !draft) return
    const built = buildPayload(draft.kind, draft.config, draft.secrets, draft.secretsSaved)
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
          kind: draft.kind.id,
          mode: draft.mode,
          scheduleMinutes: draft.scheduleMinutes,
          enabled: draft.enabled,
          config: built.config,
          secrets: built.secrets,
        },
      })
      setDraft(null)
    })
  }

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
      </div>
      <RunnerStatus catalog={catalog} onRefresh={() => void refresh()} />
      {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}

      {!draft && !picking && (
        <>
          {connectors.length === 0 && <p className="text-sm text-muted-foreground">{t("connectors.empty")}</p>}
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
                      {kindOf(c.kind)?.label ?? c.kind} · {t(`connectors.modes.${c.mode}`)} · {scheduleLabel(c.scheduleMinutes)} · <code>{c.connector}</code>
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
          <Button size="sm" variant="outline" disabled={!catalog?.kinds.length} onClick={() => setPicking(true)}>
            <Plug className="mr-1 h-4 w-4" />
            {t("connectors.add")}
          </Button>
        </>
      )}

      {picking && catalog && <KindPicker kinds={catalog.kinds} onPick={start} onCancel={() => setPicking(false)} />}

      {draft && (
        <ConnectorForm
          projectPath={projectPath}
          draft={draft}
          setDraft={setDraft}
          scheduleLabel={scheduleLabel}
          onSave={() => void save()}
          onCancel={() => {
            setDraft(null)
            setError(null)
          }}
        />
      )}
    </div>
  )
}

function RunnerStatus({ catalog, onRefresh }: { catalog: Catalog | null; onRefresh: () => void }) {
  const { t } = useTranslation()
  if (!catalog) return null
  const managed = catalog.managed
  if (catalog.online) {
    const runner = catalog.runners[0]
    return (
      <div className="flex items-center gap-2 rounded-md border border-emerald-500/30 bg-emerald-500/5 px-3 py-2 text-xs">
        <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-600" />
        <span>
          {managed?.state === "running" ? t("connectors.runner.managed") : t("connectors.runner.online", { count: catalog.runners.length })}
          {Array.isArray(runner?.info?.roots) && (runner.info.roots as string[]).length > 0 && (
            <span className="text-muted-foreground"> · {t("connectors.runner.roots", { roots: (runner.info.roots as string[]).join(", ") })}</span>
          )}
        </span>
      </div>
    )
  }
  const starting = managed?.state === "starting" || managed?.state === "running" || managed?.state === "restarting"
  return (
    <div className="flex items-start gap-2 rounded-md border border-amber-500/40 bg-amber-500/5 px-3 py-2 text-xs">
      {starting ? <Loader2 className="mt-0.5 h-4 w-4 shrink-0 animate-spin" /> : <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0 text-amber-600" />}
      <div className="min-w-0 flex-1">
        <div className="font-medium">{starting ? t("connectors.runner.starting") : t("connectors.runner.offline")}</div>
        {managed?.detail && <div className="mt-0.5 break-words text-muted-foreground">{managed.detail}</div>}
      </div>
      <Button size="sm" variant="ghost" className="h-6 px-2" aria-label={t("connectors.runner.refresh")} onClick={onRefresh}>
        <RefreshCw className="h-3.5 w-3.5" />
      </Button>
    </div>
  )
}

function KindPicker({ kinds, onPick, onCancel }: { kinds: KindSpec[]; onPick: (k: KindSpec) => void; onCancel: () => void }) {
  const { t } = useTranslation()
  const [query, setQuery] = useState("")
  const shown = kinds.filter((k) => `${k.label} ${k.description} ${k.category}`.toLowerCase().includes(query.trim().toLowerCase()))
  return (
    <div className="space-y-3">
      <div className="flex items-center gap-2">
        <Button size="sm" variant="ghost" className="h-7 px-2" onClick={onCancel} aria-label={t("connectors.cancel")}>
          <ArrowLeft className="h-4 w-4" />
        </Button>
        <h3 className="text-sm font-semibold">{t("connectors.pickKind")}</h3>
      </div>
      {kinds.length > 6 && (
        <div className="relative">
          <Search className="absolute left-2 top-2.5 h-4 w-4 text-muted-foreground" />
          <Input className="pl-8" value={query} onChange={(e) => setQuery(e.target.value)} placeholder={t("connectors.searchKinds")} />
        </div>
      )}
      {byCategory(shown).map(([category, list]) => (
        <div key={category}>
          <div className="mb-1 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">{category}</div>
          <div className="grid gap-2 sm:grid-cols-2">
            {list.map((k) => (
              <button key={k.id} type="button" className="rounded-md border p-3 text-left text-sm hover:border-primary hover:bg-accent/40" onClick={() => onPick(k)}>
                <div className="flex items-center justify-between font-medium">
                  {k.label}
                  <ChevronRight className="h-4 w-4 text-muted-foreground" />
                </div>
                <div className="mt-1 text-xs text-muted-foreground">{k.description}</div>
              </button>
            ))}
          </div>
        </div>
      ))}
    </div>
  )
}

function ConnectorForm({
  projectPath,
  draft,
  setDraft,
  scheduleLabel,
  onSave,
  onCancel,
}: {
  projectPath: string
  draft: Draft
  setDraft: (d: Draft) => void
  scheduleLabel: (m: number) => string
  onSave: () => void
  onCancel: () => void
}) {
  const { t } = useTranslation()
  const [probe, setProbe] = useState<ProbeState | null>(null)
  const [discovery, setDiscovery] = useState<Discovery | null>(null)
  const [showAdvanced, setShowAdvanced] = useState(false)
  const [browsing, setBrowsing] = useState<FieldSpec | null>(null)
  const kind = draft.kind
  const setConfig = (name: string, value: unknown) => setDraft({ ...draft, config: { ...draft.config, [name]: value } })
  const setSecret = (name: string, value: string) => setDraft({ ...draft, secrets: { ...draft.secrets, [name]: value } })

  const ask = async (action: string) => {
    const built = buildPayload(kind, draft.config, draft.secrets, draft.secretsSaved)
    const config = "config" in built ? built.config : draft.config
    const secrets = "secrets" in built ? built.secrets : draft.secrets
    setProbe({ action, busy: true })
    try {
      const answer = await runProbe(projectPath, { kind: kind.id, action, config, secrets, connectorId: draft.id })
      if (answer.status === "ok") {
        const result = (answer.result ?? {}) as Discovery
        if (action === "discover") {
          setDiscovery(result)
          setDraft({ ...draft, config: applySuggestions(kind, draft.config, result) })
        }
        setProbe({ action, busy: false, ok: true, message: result.message ?? t("connectors.probeOk") })
      } else {
        setProbe({ action, busy: false, ok: false, message: answer.error ?? answer.status })
      }
    } catch (err) {
      setProbe({ action, busy: false, ok: false, message: err instanceof Error ? err.message : String(err) })
    }
  }

  const visible = kind.fields.filter((f) => fieldVisible(f, draft.config))
  const basic = visible.filter((f) => !f.advanced)
  const advanced = visible.filter((f) => f.advanced)
  const canTest = kind.probes.includes("test")
  const canDiscover = kind.probes.includes("discover")

  return (
    <div className="space-y-4 rounded-md border p-4">
      <div className="flex items-start gap-2">
        <Button size="sm" variant="ghost" className="h-7 px-2" onClick={onCancel} aria-label={t("connectors.cancel")}>
          <ArrowLeft className="h-4 w-4" />
        </Button>
        <div>
          <h3 className="text-sm font-semibold">{draft.id ? t("connectors.editTitle", { kind: kind.label }) : t("connectors.newTitle", { kind: kind.label })}</h3>
          <p className="text-xs text-muted-foreground">{kind.description}</p>
        </div>
      </div>

      <label className="block text-xs">
        <span className="mb-1 block font-medium">{t("connectors.name")}</span>
        <Input value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} placeholder={t("connectors.namePlaceholder")} />
      </label>

      <div className="grid gap-3 sm:grid-cols-2">
        {basic.map((f) => (
          <FieldInput key={f.name} field={f} draft={draft} discovery={discovery} setConfig={setConfig} setSecret={setSecret} onBrowse={() => setBrowsing(f)} />
        ))}
      </div>

      {advanced.length > 0 && (
        <div>
          <button type="button" className="text-xs font-medium text-muted-foreground hover:text-foreground" onClick={() => setShowAdvanced(!showAdvanced)}>
            {showAdvanced ? "▾" : "▸"} {t("connectors.advanced")}
          </button>
          {showAdvanced && (
            <div className="mt-2 grid gap-3 sm:grid-cols-2">
              {advanced.map((f) => (
                <FieldInput key={f.name} field={f} draft={draft} discovery={discovery} setConfig={setConfig} setSecret={setSecret} onBrowse={() => setBrowsing(f)} />
              ))}
            </div>
          )}
        </div>
      )}

      {browsing && (
        <FolderBrowser
          projectPath={projectPath}
          kind={kind.id}
          files
          pickFolders={browsing.type === "folder"}
          start={typeof draft.config[browsing.name] === "string" ? String(draft.config[browsing.name]) : ""}
          onPick={(path) => {
            setConfig(browsing.name, path)
            setBrowsing(null)
          }}
          onClose={() => setBrowsing(null)}
        />
      )}

      {(canTest || canDiscover) && (
        <div className="space-y-2">
          <div className="flex flex-wrap gap-2">
            {canTest && (
              <Button size="sm" variant="outline" disabled={probe?.busy} onClick={() => void ask("test")}>
                {probe?.busy && probe.action === "test" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <CheckCircle2 className="mr-1 h-3.5 w-3.5" />}
                {t("connectors.test")}
              </Button>
            )}
            {canDiscover && (
              <Button size="sm" variant="outline" disabled={probe?.busy} onClick={() => void ask("discover")}>
                {probe?.busy && probe.action === "discover" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Search className="mr-1 h-3.5 w-3.5" />}
                {kind.fields.some((f) => f.type === "tables") ? t("connectors.loadTables") : t("connectors.loadFields")}
              </Button>
            )}
          </div>
          {probe && !probe.busy && (
            <div className={`rounded-md px-3 py-2 text-xs ${probe.ok ? "bg-emerald-500/10 text-emerald-800 dark:text-emerald-200" : "bg-destructive/10 text-destructive"}`}>{probe.message}</div>
          )}
        </div>
      )}

      <div className="grid gap-3 sm:grid-cols-2">
        {kind.modes.length > 1 && (
          <label className="text-xs">
            <span className="mb-1 block font-medium">{t("connectors.mode")}</span>
            <select className="h-9 w-full rounded-md border bg-background px-2 text-sm" value={draft.mode} onChange={(e) => setDraft({ ...draft, mode: e.target.value as Mode })}>
              {kind.modes.map((m) => (
                <option key={m} value={m}>
                  {t(`connectors.modes.${m}`)}
                </option>
              ))}
            </select>
          </label>
        )}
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
      <label className="flex items-center gap-2 text-xs">
        <input type="checkbox" checked={draft.enabled} onChange={(e) => setDraft({ ...draft, enabled: e.target.checked })} />
        {t("connectors.enabled")}
      </label>
      <div className="flex gap-2">
        <Button size="sm" onClick={onSave} disabled={!draft.name.trim()}>
          {t("connectors.save")}
        </Button>
        <Button size="sm" variant="ghost" onClick={onCancel}>
          {t("connectors.cancel")}
        </Button>
      </div>
    </div>
  )
}

function FieldInput({
  field,
  draft,
  discovery,
  setConfig,
  setSecret,
  onBrowse,
}: {
  field: FieldSpec
  draft: Draft
  discovery: Discovery | null
  setConfig: (name: string, value: unknown) => void
  setSecret: (name: string, value: string) => void
  onBrowse: () => void
}) {
  const { t } = useTranslation()
  const value = draft.config[field.name]
  const label = (
    <span className="mb-1 block font-medium">
      {field.label}
      {field.required && <span className="text-destructive"> *</span>}
    </span>
  )
  const help = field.help ? <span className="mt-1 block text-muted-foreground">{field.help}</span> : null
  const wide = ["tables", "records", "json", "textarea", "list", "multiselect"].includes(field.type) ? "sm:col-span-2" : ""
  const text = typeof value === "string" || typeof value === "number" ? String(value) : ""

  // A text field ending in _column becomes a dropdown once fields are loaded.
  const columnChoices = field.type === "text" && field.name.endsWith("_column") ? discovery?.fields : undefined

  let control: React.ReactNode
  switch (field.type) {
    case "secret": {
      const saved = draft.secretsSaved.includes(field.name)
      const env = typeof value === "string" && value.startsWith("env:")
      control = (
        <Input
          type="password"
          autoComplete="new-password"
          value={draft.secrets[field.name] ?? ""}
          onChange={(e) => setSecret(field.name, e.target.value)}
          placeholder={saved ? t("connectors.secretSaved") : env ? String(value) : (field.placeholder ?? "")}
        />
      )
      break
    }
    case "select":
      control = (
        <select className="h-9 w-full rounded-md border bg-background px-2 text-sm" value={text} onChange={(e) => setConfig(field.name, e.target.value)}>
          {!field.required && <option value="">—</option>}
          {(field.options ?? []).map((o) => (
            <option key={o.value} value={o.value}>
              {o.label}
            </option>
          ))}
        </select>
      )
      break
    case "multiselect": {
      const chosen = Array.isArray(value) ? (value as string[]) : []
      control = (
        <div className="flex flex-wrap gap-2">
          {(field.options ?? []).map((o) => (
            <label key={o.value} className={`flex cursor-pointer items-center gap-1 rounded-full border px-2 py-1 ${chosen.includes(o.value) ? "border-primary bg-primary/10" : ""}`}>
              <input
                type="checkbox"
                className="h-3 w-3"
                checked={chosen.includes(o.value)}
                onChange={(e) => setConfig(field.name, e.target.checked ? [...chosen, o.value] : chosen.filter((v) => v !== o.value))}
              />
              {o.label}
            </label>
          ))}
        </div>
      )
      break
    }
    case "toggle":
      return (
        <label className="flex items-center gap-2 text-xs">
          <input type="checkbox" checked={value === true} onChange={(e) => setConfig(field.name, e.target.checked)} />
          {field.label}
        </label>
      )
    case "number":
      control = <Input inputMode="numeric" value={text} onChange={(e) => setConfig(field.name, e.target.value)} placeholder={field.placeholder} />
      break
    case "folder":
    case "file":
      control = (
        <div className="flex gap-2">
          <Input value={text} onChange={(e) => setConfig(field.name, e.target.value)} placeholder={field.placeholder ?? "/path"} spellCheck={false} />
          <Button size="sm" variant="outline" className="h-9 shrink-0" onClick={onBrowse}>
            <Folder className="mr-1 h-3.5 w-3.5" />
            {t("connectors.browse")}
          </Button>
        </div>
      )
      break
    case "list":
      control = (
        <textarea
          className="h-20 w-full rounded-md border bg-background p-2 font-mono text-xs"
          value={Array.isArray(value) ? (value as string[]).join("\n") : text}
          onChange={(e) => setConfig(field.name, e.target.value.split("\n"))}
          placeholder={field.placeholder}
          spellCheck={false}
        />
      )
      break
    case "json":
    case "textarea":
      control = (
        <textarea
          className="h-32 w-full rounded-md border bg-background p-2 font-mono text-xs"
          value={typeof value === "string" ? value : value ? JSON.stringify(value, null, 2) : ""}
          onChange={(e) => setConfig(field.name, e.target.value)}
          placeholder={field.placeholder}
          spellCheck={false}
        />
      )
      break
    case "tables":
      control = <TablesPicker value={Array.isArray(value) ? (value as string[]) : []} discovery={discovery} onChange={(v) => setConfig(field.name, v)} />
      break
    case "records":
      control = (
        <RecordsEditor
          value={(value as Record<string, TableRecords>) ?? {}}
          discovery={discovery}
          tables={draft.kind.fields.filter((f) => f.type === "tables").flatMap((f) => (Array.isArray(draft.config[f.name]) ? (draft.config[f.name] as string[]) : []))}
          onChange={(v) => setConfig(field.name, v)}
        />
      )
      break
    default:
      control = columnChoices?.length ? (
        <select className="h-9 w-full rounded-md border bg-background px-2 text-sm" value={text} onChange={(e) => setConfig(field.name, e.target.value)}>
          <option value="">—</option>
          {columnChoices.map((c) => (
            <option key={c} value={c}>
              {c}
            </option>
          ))}
        </select>
      ) : (
        <Input value={text} onChange={(e) => setConfig(field.name, e.target.value)} placeholder={field.placeholder} spellCheck={false} />
      )
  }
  return (
    <div className={`block text-xs ${wide}`}>
      {label}
      {control}
      {help}
    </div>
  )
}

function TablesPicker({ value, discovery, onChange }: { value: string[]; discovery: Discovery | null; onChange: (v: string[]) => void }) {
  const { t } = useTranslation()
  const tables = discovery?.tables
  if (!tables) {
    return (
      <div className="rounded-md border border-dashed px-3 py-2 text-muted-foreground">
        {value.length ? t("connectors.tablesChosen", { tables: value.join(", ") }) : t("connectors.tablesAll")} · {t("connectors.tablesLoadHint")}
      </div>
    )
  }
  const all = value.length === 0
  return (
    <div className="max-h-64 space-y-1 overflow-auto rounded-md border p-2">
      <label className="flex items-center gap-2 border-b pb-1 font-medium">
        <input type="checkbox" checked={all} onChange={() => onChange(all ? [tables[0]?.name].filter(Boolean) : [])} />
        {t("connectors.tablesAll")}
      </label>
      {tables.map((tb) => {
        const checked = all || value.includes(tb.name)
        return (
          <label key={tb.name} className="flex items-center gap-2">
            <input
              type="checkbox"
              checked={checked}
              onChange={(e) => {
                const current = all ? tables.map((x) => x.name) : value
                const next = e.target.checked ? [...current, tb.name] : current.filter((n) => n !== tb.name)
                onChange(next.length === tables.length ? [] : next)
              }}
            />
            <span className="font-mono">{tb.name}</span>
            <span className="text-muted-foreground">
              {tb.rows !== null && tb.rows !== undefined ? t("connectors.rows", { count: tb.rows }) : ""} · {t("connectors.columns", { count: tb.columns.length })}
              {tb.foreignKeys.length > 0 && ` · → ${tb.foreignKeys.map((f) => f.table).join(", ")}`}
            </span>
          </label>
        )
      })}
    </div>
  )
}

function RecordsEditor({ value, discovery, tables, onChange }: { value: Record<string, TableRecords>; discovery: Discovery | null; tables: string[]; onChange: (v: Record<string, TableRecords>) => void }) {
  const { t } = useTranslation()
  const known = discovery?.tables
  const shown = useMemo(() => {
    if (!known) return []
    const wanted = new Set(tables.length ? tables : known.map((x) => x.name))
    return known.filter((x) => wanted.has(x.name))
  }, [known, tables])
  if (!known) {
    const count = Object.keys(value).length
    return <div className="rounded-md border border-dashed px-3 py-2 text-muted-foreground">{count ? t("connectors.recordsSet", { count }) : t("connectors.recordsAuto")}</div>
  }
  const update = (table: string, spec: TableRecords) => onChange(recordsForTables({ ...value, [table]: spec }, tables, known.map((x) => x.name)))
  return (
    <div className="space-y-2">
      {shown.map((tb) => {
        const spec = value[tb.name] ?? {}
        const keys = new Set([...tb.primaryKey, ...tb.foreignKeys.flatMap((f) => f.columns)])
        const candidates = tb.columns.map((c) => c.name).filter((c) => !keys.has(c))
        const chosen = spec.value_columns ?? []
        return (
          <div key={tb.name} className="rounded-md border p-2">
            <div className="mb-1 font-mono font-medium">{tb.name}</div>
            <div className="grid gap-2 sm:grid-cols-[180px_1fr]">
              <label>
                <span className="mb-0.5 block text-muted-foreground">{t("connectors.nameColumn")}</span>
                <select className="h-8 w-full rounded-md border bg-background px-2" value={spec.name_column ?? ""} onChange={(e) => update(tb.name, { ...spec, name_column: e.target.value || undefined })}>
                  <option value="">{t("connectors.byId")}</option>
                  {candidates.map((c) => (
                    <option key={c} value={c}>
                      {c}
                    </option>
                  ))}
                </select>
              </label>
              <div>
                <span className="mb-0.5 block text-muted-foreground">{t("connectors.valueColumns")}</span>
                <div className="flex flex-wrap gap-1">
                  {candidates
                    .filter((c) => c !== spec.name_column)
                    .map((c) => (
                      <label key={c} className={`flex cursor-pointer items-center gap-1 rounded-full border px-2 py-0.5 ${chosen.includes(c) ? "border-primary bg-primary/10" : ""}`}>
                        <input
                          type="checkbox"
                          className="h-3 w-3"
                          checked={chosen.includes(c)}
                          onChange={(e) => update(tb.name, { ...spec, value_columns: e.target.checked ? [...chosen, c] : chosen.filter((v) => v !== c) })}
                        />
                        {c}
                      </label>
                    ))}
                </div>
              </div>
            </div>
          </div>
        )
      })}
      <p className="text-muted-foreground">{t("connectors.recordsHint")}</p>
    </div>
  )
}

interface BrowseResult {
  path: string
  parent: string | null
  folders: { name: string; path: string }[]
  files: { name: string; path: string; size: number }[]
}

function FolderBrowser({
  projectPath,
  kind,
  files,
  pickFolders,
  start,
  onPick,
  onClose,
}: {
  projectPath: string
  kind: string
  files: boolean
  /** A folder may be chosen too (a "folder" field takes a folder or a file). */
  pickFolders: boolean
  start: string
  onPick: (p: string) => void
  onClose: () => void
}) {
  const { t } = useTranslation()
  const [listing, setListing] = useState<BrowseResult | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const open = useCallback(
    async (path: string) => {
      setBusy(true)
      setError(null)
      try {
        const answer = await runProbe(projectPath, { kind, action: "browse", config: { path, files }, secrets: {} })
        if (answer.status === "ok") setListing(answer.result as unknown as BrowseResult)
        else if (path) {
          // A typed path outside the allowed folders: start from the top.
          setError(answer.error ?? answer.status)
          const top = await runProbe(projectPath, { kind, action: "browse", config: { path: "", files }, secrets: {} })
          if (top.status === "ok") setListing(top.result as unknown as BrowseResult)
        } else setError(answer.error ?? answer.status)
      } catch (err) {
        setError(err instanceof Error ? err.message : String(err))
      } finally {
        setBusy(false)
      }
    },
    [projectPath, kind, files],
  )

  useEffect(() => {
    void open(start)
  }, [open, start])

  return (
    <div className="rounded-md border bg-muted/20 p-3 text-xs">
      <div className="mb-2 flex items-center justify-between gap-2">
        <div className="min-w-0 truncate font-mono">{listing?.path || t("connectors.allowedFolders")}</div>
        <div className="flex shrink-0 gap-1">
          {pickFolders && listing?.path && (
            <Button size="sm" className="h-7 text-xs" onClick={() => onPick(listing.path)}>
              {t("connectors.useFolder")}
            </Button>
          )}
          <Button size="sm" variant="ghost" className="h-7 text-xs" onClick={onClose}>
            {t("connectors.cancel")}
          </Button>
        </div>
      </div>
      {error && <div className="mb-2 text-destructive">{error}</div>}
      {busy && !listing ? (
        <Loader2 className="h-4 w-4 animate-spin" />
      ) : (
        <ul className="max-h-60 overflow-auto">
          {listing?.parent && (
            <li>
              <button type="button" className="flex w-full items-center gap-2 rounded px-1 py-1 hover:bg-accent" onClick={() => void open(listing.parent ?? "")}>
                <ArrowLeft className="h-3.5 w-3.5" /> ..
              </button>
            </li>
          )}
          {listing?.folders.map((f) => (
            <li key={f.path}>
              <button type="button" className="flex w-full items-center gap-2 rounded px-1 py-1 text-left hover:bg-accent" onClick={() => void open(f.path)}>
                <Folder className="h-3.5 w-3.5 text-amber-600" /> {f.name}
              </button>
            </li>
          ))}
          {files &&
            listing?.files.map((f) => (
              <li key={f.path}>
                <button type="button" className="flex w-full items-center gap-2 rounded px-1 py-1 text-left hover:bg-accent" onClick={() => onPick(f.path)}>
                  <FileText className="h-3.5 w-3.5" /> {f.name}
                </button>
              </li>
            ))}
          {listing && listing.folders.length === 0 && (!files || listing.files.length === 0) && <li className="px-1 py-1 text-muted-foreground">{t("connectors.emptyFolder")}</li>}
        </ul>
      )}
    </div>
  )
}
