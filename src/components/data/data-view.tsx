import { useCallback, useEffect, useMemo, useState, type Dispatch, type SetStateAction } from "react"
import { useTranslation } from "react-i18next"
import { invoke } from "@tauri-apps/api/core"
import { CheckCircle2, Database, GitBranch, Loader2, MessageSquareText, Network, Pencil, Workflow, Plus, RefreshCw, ScanSearch, Sparkles, Trash2, Undo2 } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { MermaidDiagram } from "@/components/mermaid-diagram"
import { ModelCanvasTab, type KeyGuess } from "@/components/data/model-canvas"
import { useWikiStore } from "@/stores/wiki-store"
import {
  lineageDiagram,
  ontologyDiagram,
  recommendationDiagram,
  schemaDiagram,
  type LineageData,
  type OntologyModel,
  type Recommendation,
  type SchemaTable,
} from "@/lib/data-diagrams"
import { emptyOntology, fkChoices, ontologyProblems, renameEntity, tableKey } from "@/lib/data-model"

interface CatalogTable extends SchemaTable {
  connectorId: string
  scannedAt: string
}

interface Connector {
  id: string
  name: string
  kind: string
  connector: string
  mode: string
}

interface Version {
  version: number
  status: "draft" | "approved" | "archived"
  note: string
  author: string
  createdAt: string
  approvedBy?: string | null
  approvedAt?: string | null
  model?: OntologyModel
}

interface Overview {
  connectors: Connector[]
  tables: CatalogTable[]
  described: number
  verified: number
  changes: { connector: string; table: string; change: string; detail: string; at: string }[]
  kpis: { name: string; description?: string; formula?: string; tables?: string[]; status?: string }[]
  ontology: { approved: Version | null; draft: Version | null; versions: Version[] }
  keys?: KeyGuess[]
}

type Tab = "catalog" | "model" | "ontology" | "ask" | "lineage"

const ROLES = ["fact", "dimension", "master", "event", "link", "reference", "log", "other"]
const KINDS = ["identifier", "foreign_key", "dimension", "measure", "date", "attribute", "text", "pii", "other"]
const CARDINALITIES = ["one-to-one", "one-to-many", "many-to-one", "many-to-many"]

function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err)
}

/**
 * Data: database schemas → business meaning → a governed ontology → the
 * knowledge graph; "what should I look at?" for a business question; and
 * lineage diagrams. plans/data-intelligence.md
 */
export function DataView() {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const setActiveView = useWikiStore((s) => s.setActiveView)
  const [tab, setTab] = useState<Tab>("catalog")
  const [overview, setOverview] = useState<Overview | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [notice, setNotice] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      setOverview(await invoke<Overview>("data_overview", { projectPath }))
      setError(null)
    } catch (err) {
      setError(errorText(err))
    }
  }, [projectPath])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const run = async (key: string, action: () => Promise<string | void>) => {
    setBusy(key)
    setError(null)
    setNotice(null)
    try {
      const message = await action()
      if (message) setNotice(message)
      await refresh()
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(null)
    }
  }

  if (!projectPath) return null

  const tabs: { id: Tab; icon: typeof Database; label: string }[] = [
    { id: "catalog", icon: Database, label: t("data.tabs.catalog") },
    { id: "model", icon: Workflow, label: t("data.tabs.model") },
    { id: "ontology", icon: Network, label: t("data.tabs.ontology") },
    { id: "ask", icon: MessageSquareText, label: t("data.tabs.ask") },
    { id: "lineage", icon: GitBranch, label: t("data.tabs.lineage") },
  ]

  return (
    <div className="flex h-full flex-col">
      <div className="border-b px-6 pt-5">
        <div className="flex items-start justify-between gap-4">
          <div>
            <h1 className="text-lg font-semibold">{t("data.title")}</h1>
            <p className="mt-1 max-w-3xl text-sm text-muted-foreground">{t("data.subtitle")}</p>
          </div>
          <Button size="sm" variant="ghost" onClick={() => void refresh()} aria-label={t("data.refresh")}>
            <RefreshCw className="h-4 w-4" />
          </Button>
        </div>
        <div className="mt-4 flex gap-1">
          {tabs.map((x) => (
            <button
              key={x.id}
              type="button"
              className={`flex items-center gap-1.5 rounded-t-md border-b-2 px-3 py-2 text-sm ${tab === x.id ? "border-primary font-medium" : "border-transparent text-muted-foreground hover:text-foreground"}`}
              onClick={() => {
                setTab(x.id)
                setNotice(null)
                setError(null)
              }}
            >
              <x.icon className="h-4 w-4" />
              {x.label}
            </button>
          ))}
        </div>
      </div>
      <div className="min-h-0 flex-1 overflow-auto px-6 py-5">
        {error && <div className="mb-4 rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}
        {notice && <div className="mb-4 rounded-md border border-emerald-500/40 bg-emerald-500/5 px-3 py-2 text-xs">{notice}</div>}
        {!overview ? (
          !error && <Loader2 className="h-5 w-5 animate-spin" />
        ) : tab === "catalog" ? (
          <CatalogTab overview={overview} busy={busy} run={run} projectPath={projectPath} openConnectors={() => setActiveView("settings")} />
        ) : tab === "model" ? (
          <ModelCanvasTab
            projectPath={projectPath}
            tables={overview.tables}
            connectors={overview.connectors}
            draft={overview.ontology.draft}
            approved={overview.ontology.approved}
            keys={overview.keys}
            busy={busy}
            run={run}
          />
        ) : tab === "ontology" ? (
          <OntologyTab overview={overview} busy={busy} run={run} projectPath={projectPath} />
        ) : tab === "ask" ? (
          <AskTab overview={overview} projectPath={projectPath} />
        ) : (
          <LineageTab overview={overview} projectPath={projectPath} />
        )}
      </div>
    </div>
  )
}

type Run = (key: string, action: () => Promise<string | void>) => Promise<void>

function StatusBadge({ status, confidence }: { status?: string; confidence?: number }) {
  const { t } = useTranslation()
  if (!status) return null
  const tone = status === "inferred" ? "bg-amber-500/15 text-amber-800 dark:text-amber-200" : "bg-emerald-500/15 text-emerald-800 dark:text-emerald-200"
  return (
    <span className={`rounded-full px-1.5 py-0.5 text-[10px] ${tone}`} title={t("data.statusHelp")}>
      {t(`data.status.${status}`)}
      {status === "inferred" && typeof confidence === "number" && ` ${Math.round(confidence * 100)}%`}
    </span>
  )
}

function CatalogTab({ overview, busy, run, projectPath, openConnectors }: { overview: Overview; busy: string | null; run: Run; projectPath: string; openConnectors: () => void }) {
  const { t } = useTranslation()
  const [selected, setSelected] = useState<string | null>(null)
  const [showDiagram, setShowDiagram] = useState(false)
  const scannable = overview.connectors
  const byConnector = useMemo(() => {
    const groups = new Map<string, CatalogTable[]>()
    for (const tb of overview.tables) groups.set(tb.connector, [...(groups.get(tb.connector) ?? []), tb])
    return [...groups.entries()]
  }, [overview.tables])
  const current = overview.tables.find((x) => tableKey(x) === selected) ?? null

  return (
    <div className="space-y-6">
      <section className="space-y-2">
        <h2 className="text-sm font-semibold">{t("data.sources")}</h2>
        {scannable.length === 0 ? (
          <div className="rounded-md border border-dashed p-4 text-sm text-muted-foreground">
            {t("data.noConnectors")}{" "}
            <button type="button" className="underline" onClick={openConnectors}>
              {t("data.openConnectors")}
            </button>
          </div>
        ) : (
          <div className="flex flex-wrap gap-2">
            {scannable.map((c) => (
              <Button
                key={c.id}
                size="sm"
                variant="outline"
                disabled={busy !== null}
                onClick={() =>
                  void run(`scan-${c.id}`, async () => {
                    const r = await invoke<{ tables: number; changes: unknown[]; firstScan: boolean }>("data_scan", { projectPath, connectorId: c.id })
                    return r.firstScan ? t("data.scanned", { name: c.name, count: r.tables }) : t("data.rescanned", { name: c.name, count: r.tables, changes: r.changes.length })
                  })
                }
              >
                {busy === `scan-${c.id}` ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <ScanSearch className="mr-1 h-3.5 w-3.5" />}
                {t("data.scan", { name: c.name })}
              </Button>
            ))}
          </div>
        )}
      </section>

      {overview.tables.length > 0 && (
        <section className="space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <h2 className="text-sm font-semibold">
              {t("data.catalog", { count: overview.tables.length })}{" "}
              <span className="font-normal text-muted-foreground">{t("data.described", { described: overview.described, verified: overview.verified })}</span>
            </h2>
            <div className="flex gap-2">
              <Button size="sm" variant="outline" onClick={() => setShowDiagram(!showDiagram)}>
                <Network className="mr-1 h-3.5 w-3.5" />
                {showDiagram ? t("data.hideDiagram") : t("data.showDiagram")}
              </Button>
              <Button
                size="sm"
                disabled={busy !== null}
                onClick={() =>
                  void run("interpret", async () => {
                    const r = await invoke<{ tables: number; columns: number; kpis: number; failed?: string[] }>("data_interpret", { projectPath, tables: [] })
                    const failed = r.failed ?? []
                    const done = t("data.interpreted", r)
                    return failed.length > 0 ? `${done} ${t("data.interpretFailed", { count: failed.length, tables: failed.join(", ") })}` : done
                  })
                }
              >
                {busy === "interpret" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Sparkles className="mr-1 h-3.5 w-3.5" />}
                {t("data.interpret")}
              </Button>
            </div>
          </div>
          <p className="text-xs text-muted-foreground">{t("data.interpretHint")}</p>
          {showDiagram && (
            <div className="rounded-md border p-2">
              <MermaidDiagram code={schemaDiagram(overview.tables)} />
            </div>
          )}
          <div className="grid gap-4 lg:grid-cols-[320px_1fr]">
            <div className="space-y-3">
              {byConnector.map(([connector, list]) => (
                <div key={connector}>
                  <div className="mb-1 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">{connector}</div>
                  <ul className="space-y-1">
                    {list.map((tb) => (
                      <li key={tableKey(tb)}>
                        <button
                          type="button"
                          className={`w-full rounded-md border px-2 py-1.5 text-left text-xs ${selected === tableKey(tb) ? "border-primary bg-primary/5" : "hover:bg-accent/40"}`}
                          onClick={() => setSelected(tableKey(tb))}
                        >
                          <div className="flex items-center justify-between gap-2">
                            <span className="truncate font-mono">{tb.table}</span>
                            {tb.semantics?.role && <span className="shrink-0 rounded bg-muted px-1 text-[10px]">{t(`data.roles.${tb.semantics.role}`, { defaultValue: tb.semantics.role })}</span>}
                          </div>
                          <div className="mt-0.5 flex items-center justify-between gap-2 text-muted-foreground">
                            <span className="truncate">{tb.semantics?.businessName ?? t("data.notInterpreted")}</span>
                            <span className="shrink-0">{tb.info.rows ?? "?"}</span>
                          </div>
                        </button>
                      </li>
                    ))}
                  </ul>
                </div>
              ))}
            </div>
            <div>{current ? <TableDetail table={current} projectPath={projectPath} run={run} busy={busy} /> : <p className="text-sm text-muted-foreground">{t("data.pickTable")}</p>}</div>
          </div>
        </section>
      )}

      {overview.kpis.length > 0 && (
        <section className="space-y-2">
          <h2 className="text-sm font-semibold">{t("data.kpis")}</h2>
          <ul className="grid gap-2 md:grid-cols-2">
            {overview.kpis.map((k) => (
              <li key={k.name} className="rounded-md border p-2 text-xs">
                <div className="flex items-center gap-2 font-medium">
                  {k.name} <StatusBadge status={k.status} />
                </div>
                {k.description && <div className="mt-0.5 text-muted-foreground">{k.description}</div>}
                {k.formula && <code className="mt-1 block break-words rounded bg-muted px-1 py-0.5">{k.formula}</code>}
              </li>
            ))}
          </ul>
        </section>
      )}

      {overview.changes.length > 0 && (
        <section className="space-y-2">
          <h2 className="text-sm font-semibold">{t("data.changes")}</h2>
          <ul className="space-y-1 text-xs">
            {overview.changes.slice(0, 20).map((c, i) => (
              <li key={i} className="flex gap-2">
                <span className="shrink-0 text-muted-foreground">{new Date(c.at).toLocaleString()}</span>
                <span className="font-mono">
                  {c.connector}/{c.table}
                </span>
                <span>{t(`data.change.${c.change}`, { defaultValue: c.change })}</span>
                {c.detail && <span className="text-muted-foreground">{c.detail}</span>}
              </li>
            ))}
          </ul>
        </section>
      )}
    </div>
  )
}

function TableDetail({ table, projectPath, run, busy }: { table: CatalogTable; projectPath: string; run: Run; busy: string | null }) {
  const { t } = useTranslation()
  const [editing, setEditing] = useState<string | null>(null)
  const [form, setForm] = useState<Record<string, string>>({})
  const sem = table.semantics
  const pk = new Set(table.info.primaryKey ?? [])
  const fks = new Map((table.info.foreignKeys ?? []).flatMap((f) => f.columns.map((c) => [c, f.table] as const)))

  const verify = (column: string) =>
    run(`verify-${column}`, () => invoke("data_semantics_update", { projectPath, connector: table.connector, table: table.table, column }).then(() => undefined))
  const save = (column: string) =>
    run(`edit-${column}`, async () => {
      await invoke("data_semantics_update", { projectPath, connector: table.connector, table: table.table, column, info: form })
      setEditing(null)
    })
  const startEdit = (column: string, info: Record<string, unknown> | null | undefined, fields: string[]) => {
    setForm(Object.fromEntries(fields.map((f) => [f, typeof info?.[f] === "string" ? String(info[f]) : ""])))
    setEditing(column)
  }

  return (
    <div className="space-y-4 rounded-md border p-4">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="font-mono text-sm font-semibold">
              {table.connector}/{table.table}
            </h3>
            <StatusBadge status={sem?.status} confidence={sem?.confidence} />
          </div>
          {editing === "" ? (
            <div className="mt-2 grid gap-2 sm:grid-cols-2">
              <Input value={form.businessName ?? ""} onChange={(e) => setForm({ ...form, businessName: e.target.value })} placeholder={t("data.businessName")} />
              <Input value={form.concept ?? ""} onChange={(e) => setForm({ ...form, concept: e.target.value })} placeholder={t("data.concept")} />
              <select className="h-9 rounded-md border bg-background px-2 text-sm" value={form.role ?? "other"} onChange={(e) => setForm({ ...form, role: e.target.value })}>
                {ROLES.map((r) => (
                  <option key={r} value={r}>
                    {t(`data.roles.${r}`)}
                  </option>
                ))}
              </select>
              <textarea className="h-16 rounded-md border bg-background p-2 text-sm sm:col-span-2" value={form.description ?? ""} onChange={(e) => setForm({ ...form, description: e.target.value })} placeholder={t("data.description")} />
              <div className="flex gap-2 sm:col-span-2">
                <Button size="sm" disabled={busy !== null} onClick={() => void save("")}>
                  {t("data.save")}
                </Button>
                <Button size="sm" variant="ghost" onClick={() => setEditing(null)}>
                  {t("data.cancel")}
                </Button>
              </div>
            </div>
          ) : (
            <>
              <div className="mt-1 text-sm">
                {sem?.businessName ?? t("data.notInterpreted")}
                {sem?.concept && <span className="text-muted-foreground"> · {t("data.rowIs", { concept: sem.concept })}</span>}
                {sem?.role && <span className="text-muted-foreground"> · {t(`data.roles.${sem.role}`, { defaultValue: sem.role })}</span>}
              </div>
              {sem?.description && <p className="mt-1 text-xs text-muted-foreground">{sem.description}</p>}
            </>
          )}
        </div>
        {editing !== "" && (
          <div className="flex shrink-0 gap-1">
            {sem?.status === "inferred" && (
              <Button size="sm" variant="outline" className="h-7 text-xs" disabled={busy !== null} onClick={() => void verify("")}>
                <CheckCircle2 className="mr-1 h-3.5 w-3.5" />
                {t("data.verify")}
              </Button>
            )}
            <Button size="sm" variant="ghost" className="h-7 px-2" aria-label={t("data.edit")} onClick={() => startEdit("", sem as Record<string, unknown>, ["businessName", "concept", "role", "description"])}>
              <Pencil className="h-3.5 w-3.5" />
            </Button>
          </div>
        )}
      </div>
      <div className="text-xs text-muted-foreground">
        {t("data.tableFacts", { rows: table.info.rows ?? "?", columns: table.info.columns?.length ?? 0, scanned: new Date(table.scannedAt).toLocaleString() })}
      </div>
      <table className="w-full text-xs">
        <thead>
          <tr className="border-b text-left text-muted-foreground">
            <th className="py-1 pr-2 font-medium">{t("data.column")}</th>
            <th className="py-1 pr-2 font-medium">{t("data.type")}</th>
            <th className="py-1 pr-2 font-medium">{t("data.meaning")}</th>
            <th className="py-1 pr-2 font-medium">{t("data.kind")}</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {(table.info.columns ?? []).map((c) => {
            const meaning = table.columns?.[c.name]
            return (
              <tr key={c.name} className="border-b align-top last:border-0">
                <td className="py-1.5 pr-2 font-mono">
                  {c.name}
                  {pk.has(c.name) && <span className="ml-1 rounded bg-muted px-1 text-[10px]">PK</span>}
                  {fks.has(c.name) && <span className="ml-1 rounded bg-muted px-1 text-[10px]">→ {fks.get(c.name)}</span>}
                </td>
                <td className="py-1.5 pr-2 text-muted-foreground">{c.type}</td>
                <td className="py-1.5 pr-2">
                  {editing === c.name ? (
                    <div className="space-y-1">
                      <Input className="h-7 text-xs" value={form.businessName ?? ""} onChange={(e) => setForm({ ...form, businessName: e.target.value })} placeholder={t("data.businessName")} />
                      <Input className="h-7 text-xs" value={form.meaning ?? ""} onChange={(e) => setForm({ ...form, meaning: e.target.value })} placeholder={t("data.meaning")} />
                    </div>
                  ) : (
                    <>
                      <div>{meaning?.businessName ?? "—"}</div>
                      {meaning?.meaning && <div className="text-muted-foreground">{meaning.meaning}</div>}
                    </>
                  )}
                </td>
                <td className="py-1.5 pr-2">
                  {editing === c.name ? (
                    <select className="h-7 rounded-md border bg-background px-1" value={form.kind ?? "other"} onChange={(e) => setForm({ ...form, kind: e.target.value })}>
                      {KINDS.map((k) => (
                        <option key={k} value={k}>
                          {t(`data.kinds.${k}`)}
                        </option>
                      ))}
                    </select>
                  ) : (
                    meaning?.kind && (
                      <span className="flex flex-wrap items-center gap-1">
                        {t(`data.kinds.${meaning.kind}`, { defaultValue: meaning.kind })}
                        <StatusBadge status={meaning.status} confidence={meaning.confidence} />
                      </span>
                    )
                  )}
                </td>
                <td className="py-1.5 text-right">
                  {editing === c.name ? (
                    <div className="flex justify-end gap-1">
                      <Button size="sm" className="h-6 text-xs" disabled={busy !== null} onClick={() => void save(c.name)}>
                        {t("data.save")}
                      </Button>
                      <Button size="sm" variant="ghost" className="h-6 text-xs" onClick={() => setEditing(null)}>
                        {t("data.cancel")}
                      </Button>
                    </div>
                  ) : (
                    <div className="flex justify-end gap-1">
                      {meaning?.status === "inferred" && (
                        <Button size="sm" variant="ghost" className="h-6 px-1.5" aria-label={t("data.verify")} disabled={busy !== null} onClick={() => void verify(c.name)}>
                          <CheckCircle2 className="h-3.5 w-3.5" />
                        </Button>
                      )}
                      <Button size="sm" variant="ghost" className="h-6 px-1.5" aria-label={t("data.edit")} onClick={() => startEdit(c.name, meaning as Record<string, unknown>, ["businessName", "meaning", "kind"])}>
                        <Pencil className="h-3.5 w-3.5" />
                      </Button>
                    </div>
                  )}
                </td>
              </tr>
            )
          })}
        </tbody>
      </table>
    </div>
  )
}

function OntologyTab({ overview, busy, run, projectPath }: { overview: Overview; busy: string | null; run: Run; projectPath: string }) {
  const { t } = useTranslation()
  const { approved, draft, versions } = overview.ontology
  const [model, setModel] = useState<OntologyModel | null>(null)
  const [note, setNote] = useState("")
  const editing = model !== null

  useEffect(() => {
    setModel(draft?.model ? { ...emptyOntology(), ...draft.model } : null)
    setNote(draft?.note ?? "")
  }, [draft])

  const shown = model ?? (approved?.model ? { ...emptyOntology(), ...approved.model } : null)
  const problems = model ? ontologyProblems(model) : []
  const tableNames = overview.tables.map(tableKey)
  const columnRefs = overview.tables.flatMap((tb) => (tb.info.columns ?? []).map((c) => `${tableKey(tb)}.${c.name}`))

  const saveDraft = (m: OntologyModel) => run("save", () => invoke("data_ontology_save", { projectPath, model: m, note }).then(() => t("data.ontology.saved")))

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center gap-2">
        <div className="mr-auto text-sm">
          {approved ? t("data.ontology.approvedVersion", { version: approved.version, by: approved.approvedBy ?? "" }) : t("data.ontology.noneApproved")}
          {draft && <span className="ml-2 rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px]">{t("data.ontology.draftOpen", { version: draft.version })}</span>}
        </div>
        <Button
          size="sm"
          variant="outline"
          disabled={busy !== null || overview.tables.length === 0}
          onClick={() => void run("propose", () => invoke("data_ontology_propose", { projectPath }).then(() => t("data.ontology.proposed")))}
        >
          {busy === "propose" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Sparkles className="mr-1 h-3.5 w-3.5" />}
          {t("data.ontology.propose")}
        </Button>
        {!editing && (
          <Button size="sm" variant="outline" onClick={() => setModel(approved?.model ? { ...emptyOntology(), ...structuredClone(approved.model) } : emptyOntology())}>
            <Pencil className="mr-1 h-3.5 w-3.5" />
            {approved ? t("data.ontology.edit") : t("data.ontology.start")}
          </Button>
        )}
      </div>
      {overview.tables.length === 0 && <p className="text-xs text-muted-foreground">{t("data.ontology.scanFirst")}</p>}

      {shown && shown.entities.length > 0 && (
        <div className="rounded-md border p-2">
          <MermaidDiagram code={ontologyDiagram(shown)} />
        </div>
      )}

      {editing && model && (
        <div className="space-y-5 rounded-md border p-4">
          <OntologyEditor model={model} setModel={setModel} tables={tableNames} columns={columnRefs} fkRefs={fkChoices(overview.tables)} />
          <Input value={note} onChange={(e) => setNote(e.target.value)} placeholder={t("data.ontology.note")} />
          {problems.length > 0 && (
            <ul className="list-disc space-y-0.5 rounded-md bg-destructive/10 py-2 pl-6 pr-3 text-xs text-destructive">
              {problems.map((p) => (
                <li key={p}>{p}</li>
              ))}
            </ul>
          )}
          <div className="flex flex-wrap gap-2">
            <Button size="sm" variant="outline" disabled={busy !== null} onClick={() => void saveDraft(model)}>
              {t("data.ontology.saveDraft")}
            </Button>
            <Button
              size="sm"
              disabled={busy !== null || problems.length > 0}
              onClick={() =>
                void run("approve", async () => {
                  await invoke("data_ontology_save", { projectPath, model, note })
                  const r = await invoke<{ changes: string[]; tablesMapped: number }>("data_ontology_approve", { projectPath })
                  return t("data.ontology.approved", { changes: r.changes.join("; ") || t("data.ontology.noChanges"), tables: r.tablesMapped })
                })
              }
            >
              <CheckCircle2 className="mr-1 h-3.5 w-3.5" />
              {t("data.ontology.approve")}
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={busy !== null}
              onClick={() =>
                void run("discard", async () => {
                  if (draft) await invoke("data_ontology_discard", { projectPath })
                  setModel(null)
                })
              }
            >
              {t("data.ontology.discard")}
            </Button>
          </div>
          <p className="text-xs text-muted-foreground">{t("data.ontology.approveHint")}</p>
        </div>
      )}

      {versions.length > 0 && (
        <section className="space-y-2">
          <h3 className="text-sm font-semibold">{t("data.ontology.history")}</h3>
          <ul className="space-y-1 text-xs">
            {versions.map((v) => (
              <li key={v.version} className="flex items-center gap-2">
                <span className="w-10 font-mono">v{v.version}</span>
                <span className={`rounded-full px-2 py-0.5 text-[10px] ${v.status === "approved" ? "bg-emerald-500/15" : v.status === "draft" ? "bg-amber-500/15" : "bg-muted"}`}>{t(`data.ontology.status.${v.status}`)}</span>
                <span className="text-muted-foreground">{new Date(v.approvedAt ?? v.createdAt).toLocaleString()}</span>
                <span className="truncate">{v.note}</span>
                {v.status === "archived" && (
                  <Button
                    size="sm"
                    variant="ghost"
                    className="ml-auto h-6 text-xs"
                    disabled={busy !== null}
                    onClick={() =>
                      void run(`rollback-${v.version}`, async () => {
                        const r = await invoke<{ changes: string[] }>("data_ontology_approve", { projectPath, rollbackTo: v.version })
                        return t("data.ontology.rolledBack", { version: v.version, changes: r.changes.join("; ") || t("data.ontology.noChanges") })
                      })
                    }
                  >
                    <Undo2 className="mr-1 h-3 w-3" />
                    {t("data.ontology.rollback")}
                  </Button>
                )}
              </li>
            ))}
          </ul>
        </section>
      )}
    </div>
  )
}

function OntologyEditor({ model, setModel, tables, columns, fkRefs }: { model: OntologyModel; setModel: Dispatch<SetStateAction<OntologyModel | null>>; tables: string[]; columns: string[]; fkRefs: string[] }) {
  const { t } = useTranslation()
  const names = model.entities.map((e) => e.name).filter(Boolean)
  // Every change starts from the latest model, so quick edits never undo each other.
  const change = (fn: (cur: OntologyModel) => OntologyModel) => setModel((prev) => (prev ? fn(prev) : prev))
  const set = <K extends keyof OntologyModel>(key: K, value: (cur: OntologyModel) => OntologyModel[K]) => change((cur) => ({ ...cur, [key]: value(cur) }))
  const selectCls = "h-8 w-full rounded-md border bg-background px-2 text-xs"
  return (
    <div className="space-y-5">
      <section className="space-y-2">
        <div className="flex items-center justify-between">
          <h4 className="text-sm font-semibold">{t("data.ontology.entities")}</h4>
          <Button size="sm" variant="ghost" className="h-7 text-xs" onClick={() => set("entities", (cur) => [...cur.entities, { name: "", description: "", synonyms: [], parent: "", tables: [], attributes: [] }])}>
            <Plus className="mr-1 h-3.5 w-3.5" />
            {t("data.ontology.addEntity")}
          </Button>
        </div>
        {model.entities.map((e, i) => {
          const update = (patch: Partial<typeof e>) => set("entities", (cur) => cur.entities.map((x, j) => (j === i ? { ...x, ...patch } : x)))
          return (
            <div key={i} className="grid gap-2 rounded-md border p-2 text-xs md:grid-cols-[1fr_1fr_160px_auto]">
              <Input className="h-8 text-xs" value={e.name} onChange={(ev) => change((cur) => renameEntity(cur, i, ev.target.value))} placeholder={t("data.ontology.entityName")} />
              <Input className="h-8 text-xs" value={(e.synonyms ?? []).join(", ")} onChange={(ev) => update({ synonyms: ev.target.value.split(",").map((s) => s.trim()).filter(Boolean) })} placeholder={t("data.ontology.synonyms")} />
              <select className={selectCls} value={e.parent ?? ""} onChange={(ev) => update({ parent: ev.target.value })}>
                <option value="">{t("data.ontology.noParent")}</option>
                {names.filter((n) => n !== e.name).map((n) => (
                  <option key={n} value={n}>
                    {t("data.ontology.kindOf", { name: n })}
                  </option>
                ))}
              </select>
              <Button size="sm" variant="ghost" className="h-8 px-2 text-destructive" aria-label={t("data.ontology.remove")} onClick={() => set("entities", (cur) => cur.entities.filter((_, j) => j !== i))}>
                <Trash2 className="h-3.5 w-3.5" />
              </Button>
              <Input className="h-8 text-xs md:col-span-4" value={e.description ?? ""} onChange={(ev) => update({ description: ev.target.value })} placeholder={t("data.description")} />
              <div className="flex flex-wrap gap-1 md:col-span-4">
                <span className="text-muted-foreground">{t("data.ontology.tables")}:</span>
                {tables.map((tb) => {
                  const on = (e.tables ?? []).includes(tb)
                  return (
                    <label key={tb} className={`flex cursor-pointer items-center gap-1 rounded-full border px-2 py-0.5 font-mono ${on ? "border-primary bg-primary/10" : ""}`}>
                      <input type="checkbox" className="h-3 w-3" checked={on} onChange={(ev) => update({ tables: ev.target.checked ? [...(e.tables ?? []), tb] : (e.tables ?? []).filter((x) => x !== tb) })} />
                      {tb}
                    </label>
                  )
                })}
              </div>
              {(e.attributes ?? []).length > 0 && (
                <div className="text-muted-foreground md:col-span-4">
                  {t("data.ontology.attributes")}: {(e.attributes ?? []).map((a) => `${a.name}${a.column ? ` (${a.column})` : ""}`).join(", ")}
                </div>
              )}
            </div>
          )
        })}
      </section>

      <section className="space-y-2">
        <div className="flex items-center justify-between">
          <h4 className="text-sm font-semibold">{t("data.ontology.relations")}</h4>
          <Button size="sm" variant="ghost" className="h-7 text-xs" disabled={names.length < 1} onClick={() => set("relations", (cur) => [...cur.relations, { name: "", from: names[0] ?? "", to: names[1] ?? names[0] ?? "", cardinality: "one-to-many", description: "", via: "" }])}>
            <Plus className="mr-1 h-3.5 w-3.5" />
            {t("data.ontology.addRelation")}
          </Button>
        </div>
        {model.relations.map((r, i) => {
          const update = (patch: Partial<typeof r>) => set("relations", (cur) => cur.relations.map((x, j) => (j === i ? { ...x, ...patch } : x)))
          return (
            <div key={i} className="grid items-center gap-2 text-xs md:grid-cols-[1fr_1fr_1fr_130px_1fr_auto]">
              <select className={selectCls} value={r.from} onChange={(ev) => update({ from: ev.target.value })}>
                {names.map((n) => (
                  <option key={n}>{n}</option>
                ))}
              </select>
              <Input className="h-8 text-xs" value={r.name} onChange={(ev) => update({ name: ev.target.value })} placeholder={t("data.ontology.relationName")} />
              <select className={selectCls} value={r.to} onChange={(ev) => update({ to: ev.target.value })}>
                {names.map((n) => (
                  <option key={n}>{n}</option>
                ))}
              </select>
              <select className={selectCls} value={r.cardinality ?? ""} onChange={(ev) => update({ cardinality: ev.target.value })}>
                {CARDINALITIES.map((c) => (
                  <option key={c} value={c}>
                    {t(`data.ontology.cardinality.${c}`)}
                  </option>
                ))}
              </select>
              <select className={selectCls} value={r.via ?? ""} onChange={(ev) => update({ via: ev.target.value })}>
                <option value="">{t("data.ontology.noVia")}</option>
                {fkRefs.map((c) => (
                  <option key={c} value={c}>
                    {c}
                  </option>
                ))}
              </select>
              <Button size="sm" variant="ghost" className="h-8 px-2 text-destructive" aria-label={t("data.ontology.remove")} onClick={() => set("relations", (cur) => cur.relations.filter((_, j) => j !== i))}>
                <Trash2 className="h-3.5 w-3.5" />
              </Button>
            </div>
          )
        })}
      </section>

      <section className="space-y-2">
        <div className="flex items-center justify-between">
          <h4 className="text-sm font-semibold">{t("data.ontology.metrics")}</h4>
          <Button size="sm" variant="ghost" className="h-7 text-xs" onClick={() => set("metrics", (cur) => [...cur.metrics, { name: "", description: "", formula: "", columns: [] }])}>
            <Plus className="mr-1 h-3.5 w-3.5" />
            {t("data.ontology.addMetric")}
          </Button>
        </div>
        {model.metrics.map((m, i) => {
          const update = (patch: Partial<typeof m>) => set("metrics", (cur) => cur.metrics.map((x, j) => (j === i ? { ...x, ...patch } : x)))
          return (
            <div key={i} className="grid gap-2 text-xs md:grid-cols-[1fr_2fr_1fr_auto]">
              <Input className="h-8 text-xs" value={m.name} onChange={(ev) => update({ name: ev.target.value })} placeholder={t("data.ontology.metricName")} />
              <Input className="h-8 font-mono text-xs" value={m.formula ?? ""} onChange={(ev) => update({ formula: ev.target.value })} placeholder="SUM(shop/orders.amount)" />
              <select
                className={selectCls}
                value=""
                onChange={(ev) => ev.target.value && update({ columns: [...new Set([...(m.columns ?? []), ev.target.value])] })}
              >
                <option value="">{t("data.ontology.addColumn", { count: (m.columns ?? []).length })}</option>
                {columns.map((c) => (
                  <option key={c} value={c}>
                    {c}
                  </option>
                ))}
              </select>
              <Button size="sm" variant="ghost" className="h-8 px-2 text-destructive" aria-label={t("data.ontology.remove")} onClick={() => set("metrics", (cur) => cur.metrics.filter((_, j) => j !== i))}>
                <Trash2 className="h-3.5 w-3.5" />
              </Button>
            </div>
          )
        })}
      </section>

      <section className="space-y-2">
        <div className="flex items-center justify-between">
          <h4 className="text-sm font-semibold">{t("data.ontology.rules")}</h4>
          <Button size="sm" variant="ghost" className="h-7 text-xs" onClick={() => set("rules", (cur) => [...cur.rules, { name: "", description: "" }])}>
            <Plus className="mr-1 h-3.5 w-3.5" />
            {t("data.ontology.addRule")}
          </Button>
        </div>
        {model.rules.map((r, i) => (
          <div key={i} className="grid gap-2 text-xs md:grid-cols-[1fr_3fr_auto]">
            <Input className="h-8 text-xs" value={r.name} onChange={(ev) => set("rules", (cur) => cur.rules.map((x, j) => (j === i ? { ...x, name: ev.target.value } : x)))} placeholder={t("data.ontology.ruleName")} />
            <Input className="h-8 text-xs" value={r.description ?? ""} onChange={(ev) => set("rules", (cur) => cur.rules.map((x, j) => (j === i ? { ...x, description: ev.target.value } : x)))} placeholder={t("data.description")} />
            <Button size="sm" variant="ghost" className="h-8 px-2 text-destructive" aria-label={t("data.ontology.remove")} onClick={() => set("rules", (cur) => cur.rules.filter((_, j) => j !== i))}>
              <Trash2 className="h-3.5 w-3.5" />
            </Button>
          </div>
        ))}
      </section>
    </div>
  )
}

function AskTab({ overview, projectPath }: { overview: Overview; projectPath: string }) {
  const { t } = useTranslation()
  const [question, setQuestion] = useState("")
  const [asked, setAsked] = useState("")
  const [answer, setAnswer] = useState<Recommendation | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const ask = async () => {
    if (!question.trim()) return
    setBusy(true)
    setError(null)
    try {
      setAnswer(await invoke<Recommendation>("data_recommend", { projectPath, question }))
      setAsked(question)
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  const priorityTone = (p?: string) => (p === "high" ? "bg-emerald-500/15" : p === "low" ? "bg-muted" : "bg-sky-500/15")

  return (
    <div className="space-y-5">
      <div className="space-y-2">
        <textarea
          className="h-20 w-full rounded-md border bg-background p-3 text-sm"
          value={question}
          onChange={(e) => setQuestion(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) void ask()
          }}
          placeholder={t("data.ask.placeholder")}
        />
        <div className="flex flex-wrap items-center gap-2">
          <Button size="sm" disabled={busy || !question.trim() || overview.tables.length === 0} onClick={() => void ask()}>
            {busy ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Sparkles className="mr-1 h-3.5 w-3.5" />}
            {t("data.ask.go")}
          </Button>
          {[t("data.ask.example1"), t("data.ask.example2")].map((ex) => (
            <button key={ex} type="button" className="rounded-full border px-2 py-0.5 text-xs text-muted-foreground hover:text-foreground" onClick={() => setQuestion(ex)}>
              {ex}
            </button>
          ))}
        </div>
        {overview.tables.length === 0 && <p className="text-xs text-muted-foreground">{t("data.ontology.scanFirst")}</p>}
      </div>
      {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}
      {answer && (
        <div className="space-y-5">
          {answer.summary && <p className="text-sm">{answer.summary}</p>}
          {recommendationDiagram(asked, answer) && (
            <div className="rounded-md border p-2">
              <MermaidDiagram code={recommendationDiagram(asked, answer)} />
            </div>
          )}
          {answer.concepts.length > 0 && (
            <section>
              <h3 className="mb-1 text-sm font-semibold">{t("data.ask.concepts")}</h3>
              <div className="flex flex-wrap gap-2 text-xs">
                {answer.concepts.map((c) => (
                  <span key={c.name} className="rounded-md border px-2 py-1" title={c.why}>
                    <b>{c.name}</b>
                    {c.why && <span className="text-muted-foreground"> — {c.why}</span>}
                  </span>
                ))}
              </div>
            </section>
          )}
          {answer.tables.length > 0 && (
            <section>
              <h3 className="mb-1 text-sm font-semibold">{t("data.ask.tables")}</h3>
              <ul className="space-y-2 text-xs">
                {answer.tables.map((tb) => (
                  <li key={tb.table} className="rounded-md border p-2">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-mono font-medium">{tb.table}</span>
                      {tb.businessName && <span className="text-muted-foreground">{tb.businessName}</span>}
                      <span className={`rounded-full px-2 py-0.5 text-[10px] ${priorityTone(tb.priority)}`}>{t(`data.ask.priority.${tb.priority ?? "medium"}`)}</span>
                      {tb.rows !== null && tb.rows !== undefined && <span className="text-muted-foreground">{t("data.rowsCount", { count: tb.rows })}</span>}
                    </div>
                    {tb.why && <div className="mt-1">{tb.why}</div>}
                    {(tb.columns ?? []).length > 0 && <div className="mt-1 font-mono text-muted-foreground">{(tb.columns ?? []).join(", ")}</div>}
                  </li>
                ))}
              </ul>
            </section>
          )}
          {answer.joins.length > 0 && (
            <section>
              <h3 className="mb-1 text-sm font-semibold">{t("data.ask.joins")}</h3>
              <ul className="space-y-0.5 font-mono text-xs">
                {answer.joins.map((j, i) => (
                  <li key={i}>
                    {j.from} = {j.to}
                  </li>
                ))}
              </ul>
            </section>
          )}
          {answer.metrics.length > 0 && (
            <section>
              <h3 className="mb-1 text-sm font-semibold">{t("data.ask.metrics")}</h3>
              <ul className="space-y-1 text-xs">
                {answer.metrics.map((m) => (
                  <li key={m.name}>
                    <b>{m.name}</b>
                    {m.formula && <code className="ml-2 rounded bg-muted px-1">{m.formula}</code>}
                    {m.why && <span className="text-muted-foreground"> — {m.why}</span>}
                  </li>
                ))}
              </ul>
            </section>
          )}
          {answer.missing.length > 0 && (
            <section>
              <h3 className="mb-1 text-sm font-semibold">{t("data.ask.missing")}</h3>
              <ul className="space-y-1 text-xs">
                {answer.missing.map((m) => (
                  <li key={m.data} className="rounded-md border border-dashed border-destructive/40 p-2">
                    <b>{m.data}</b>
                    {m.why && <span> — {m.why}</span>}
                    {m.suggestedSource && <div className="text-muted-foreground">{t("data.ask.suggestedSource", { source: m.suggestedSource })}</div>}
                  </li>
                ))}
              </ul>
            </section>
          )}
          {answer.investigations.length > 0 && (
            <section>
              <h3 className="mb-1 text-sm font-semibold">{t("data.ask.investigations")}</h3>
              <ol className="list-decimal space-y-1 pl-5 text-xs">
                {answer.investigations.map((s, i) => (
                  <li key={i}>
                    {s.step}
                    {s.hypothesis && <div className="text-muted-foreground">{t("data.ask.hypothesis", { text: s.hypothesis })}</div>}
                  </li>
                ))}
              </ol>
              <p className="mt-2 text-xs italic text-muted-foreground">{t("data.ask.notCauses")}</p>
            </section>
          )}
          {(answer.dropped ?? []).length > 0 && <p className="text-xs text-muted-foreground">{t("data.ask.dropped", { count: (answer.dropped ?? []).length })}</p>}
        </div>
      )}
    </div>
  )
}

function LineageTab({ overview, projectPath }: { overview: Overview; projectPath: string }) {
  const { t } = useTranslation()
  const [data, setData] = useState<LineageData | null>(null)
  const [view, setView] = useState<"lineage" | "schema" | "ontology">("lineage")
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    invoke<LineageData>("data_lineage", { projectPath })
      .then(setData)
      .catch((err) => setError(errorText(err)))
  }, [projectPath, overview])

  const code = view === "lineage" ? lineageDiagram(data) : view === "schema" ? schemaDiagram(overview.tables) : ontologyDiagram(data?.ontology)
  return (
    <div className="space-y-4">
      <div className="flex gap-2">
        {(["lineage", "schema", "ontology"] as const).map((v) => (
          <Button key={v} size="sm" variant={view === v ? "default" : "outline"} onClick={() => setView(v)}>
            {t(`data.lineage.${v}`)}
          </Button>
        ))}
      </div>
      <p className="text-xs text-muted-foreground">{t(`data.lineage.${view}Hint`)}</p>
      {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}
      {code ? (
        <div className="rounded-md border p-2">
          <MermaidDiagram code={code} />
        </div>
      ) : (
        <p className="text-sm text-muted-foreground">{t("data.lineage.empty")}</p>
      )}
      {view === "lineage" && data && data.tables.length > 0 && (
        <table className="w-full text-xs">
          <thead>
            <tr className="border-b text-left text-muted-foreground">
              <th className="py-1 font-medium">{t("data.lineage.table")}</th>
              <th className="py-1 font-medium">{t("data.lineage.rows")}</th>
              <th className="py-1 font-medium">{t("data.lineage.synced")}</th>
              <th className="py-1 font-medium">{t("data.lineage.entity")}</th>
              <th className="py-1 font-medium">{t("data.lineage.graph")}</th>
            </tr>
          </thead>
          <tbody>
            {data.tables.map((tb) => (
              <tr key={tb.table} className="border-b last:border-0">
                <td className="py-1 font-mono">{tb.table}</td>
                <td className="py-1">{tb.rows ?? "—"}</td>
                <td className="py-1">{tb.syncedRows ?? "—"}</td>
                <td className="py-1">{tb.entity ?? "—"}</td>
                <td className="py-1">
                  {Object.entries(tb.graphEntities ?? {})
                    .map(([type, n]) => `${n} ${type}`)
                    .join(", ") || "—"}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  )
}
