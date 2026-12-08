import { useCallback, useEffect, useMemo, useRef, useState, type PointerEvent as ReactPointerEvent } from "react"
import { useTranslation } from "react-i18next"
import { invoke } from "@tauri-apps/api/core"
import {
  ArrowRightLeft,
  Check,
  ChevronDown,
  ChevronRight,
  CircleDot,
  Loader2,
  Maximize,
  MousePointer2,
  Plus,
  Sparkles,
  Table2,
  Trash2,
  Wand2,
  X,
  ZoomIn,
  ZoomOut,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import type { OntologyModel, SchemaTable } from "@/lib/data-diagrams"
import { emptyOntology, fkChoices, ontologyProblems, renameEntity, tableKey } from "@/lib/data-model"
import {
  entityMapping,
  layoutNodes,
  mappedConnectors,
  modelFromSchema,
  relationMapping,
  viaChoices,
  type MappingState,
  type Point,
} from "@/lib/graph-model"

type Run = (key: string, action: () => Promise<string | void>) => Promise<void>
type Version = { version: number; createdAt: string; model?: OntologyModel }
type Selection = { kind: "node"; name: string } | { kind: "rel"; index: number } | null
type Tool = "select" | "connect"
/** A guessed foreign key (server/data_keys.rs). */
export interface KeyGuess {
  connector: string
  table: string
  column: string
  refTable: string
  refColumn: string
  source: string
  confidence: number
  reason: string
  status: "suggested" | "accepted" | "rejected"
}

const CARDINALITIES = ["one-to-one", "one-to-many", "many-to-one", "many-to-many"]
const RADIUS = 34
const COLORS = ["#f59e0b", "#a78bfa", "#2dd4bf", "#f472b6", "#60a5fa", "#4ade80", "#fb923c", "#f87171", "#c084fc", "#34d399", "#fbbf24", "#93c5fd"]

function colorFor(name: string): string {
  let h = 0
  for (const ch of name) h = (h * 31 + ch.charCodeAt(0)) >>> 0
  return COLORS[h % COLORS.length]
}

function layoutKey(projectPath: string): string {
  return `llm-wiki:model-layout:${projectPath}`
}

function readLayout(projectPath: string): Record<string, Point> {
  try {
    return JSON.parse(localStorage.getItem(layoutKey(projectPath)) ?? "{}") as Record<string, Point>
  } catch {
    return {}
  }
}

/** Up to two short lines for a node label. */
function labelLines(name: string): string[] {
  const words = name.split(/\s+/)
  if (name.length <= 11) return [name]
  const first: string[] = []
  while (words.length && (first.join(" ").length + words[0].length < 11 || first.length === 0)) first.push(words.shift() as string)
  const rest = words.join(" ")
  return [first.join(" ").slice(0, 13), rest.length > 12 ? `${rest.slice(0, 11)}…` : rest].filter(Boolean)
}

/**
 * Graph model canvas (Data → Model): the business ontology drawn as nodes
 * and relationships, each mapped to scanned tables and foreign keys, then
 * approved and synced into the knowledge graph. Edits the same draft as the
 * Ontology tab.
 */
export function ModelCanvasTab({
  projectPath,
  tables,
  connectors,
  draft,
  approved,
  keys = [],
  busy,
  run,
}: {
  projectPath: string
  tables: SchemaTable[]
  connectors: { id: string; connector: string; name: string }[]
  keys?: KeyGuess[]
  draft: Version | null
  approved: Version | null
  busy: string | null
  run: Run
}) {
  const { t } = useTranslation()
  const [model, setModel] = useState<OntologyModel | null>(null)
  const [dirty, setDirty] = useState(false)
  const [positions, setPositions] = useState<Record<string, Point>>(() => readLayout(projectPath))
  const [selection, setSelection] = useState<Selection>(null)
  const [tool, setTool] = useState<Tool>("select")
  const [connectFrom, setConnectFrom] = useState<string | null>(null)
  const [view, setView] = useState({ x: 0, y: 0, zoom: 1 })
  const [openTables, setOpenTables] = useState<Set<string>>(new Set())
  const svgRef = useRef<SVGSVGElement | null>(null)
  const drag = useRef<{ kind: "node"; name: string; dx: number; dy: number } | { kind: "pan"; x: number; y: number; vx: number; vy: number } | null>(null)

  // Load the saved draft, else the approved model; only when that version changes.
  const source = draft ?? approved
  const sourceKey = source ? `${draft ? "d" : "a"}${source.version}:${source.createdAt}` : "none"
  useEffect(() => {
    setModel(source?.model ? { ...emptyOntology(), ...structuredClone(source.model) } : null)
    setDirty(false)
    setSelection(null)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sourceKey])

  const names = useMemo(() => (model?.entities ?? []).map((e) => e.name), [model])
  useEffect(() => {
    setPositions((prev) => {
      const next = layoutNodes(names, prev)
      try {
        localStorage.setItem(layoutKey(projectPath), JSON.stringify(next))
      } catch {
        // per-viewer convenience only
      }
      return next
    })
  }, [names, projectPath])

  const change = useCallback((fn: (cur: OntologyModel) => OntologyModel) => {
    setModel((prev) => (prev ? fn(prev) : prev))
    setDirty(true)
  }, [])

  const toWorld = (clientX: number, clientY: number): Point => {
    const rect = svgRef.current?.getBoundingClientRect()
    return { x: (clientX - (rect?.left ?? 0) - view.x) / view.zoom, y: (clientY - (rect?.top ?? 0) - view.y) / view.zoom }
  }

  const fit = useCallback(() => {
    const pts = names.map((n) => positions[n]).filter(Boolean)
    const el = svgRef.current
    if (!pts.length || !el) return
    const xs = pts.map((p) => p.x)
    const ys = pts.map((p) => p.y)
    const [minX, maxX, minY, maxY] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)]
    const w = el.clientWidth
    const h = el.clientHeight
    const zoom = Math.min(1.4, w / (maxX - minX + 4 * RADIUS + 80), h / (maxY - minY + 4 * RADIUS + 80))
    setView({ zoom, x: w / 2 - ((minX + maxX) / 2) * zoom, y: h / 2 - ((minY + maxY) / 2) * zoom })
  }, [names, positions])

  // Fit once when a model first appears.
  const fitted = useRef(false)
  useEffect(() => {
    if (names.length && !fitted.current && Object.keys(positions).length) {
      fitted.current = true
      requestAnimationFrame(fit)
    }
  }, [names, positions, fit])

  const tableOwner = useMemo(() => {
    const out = new Map<string, string>()
    for (const e of model?.entities ?? []) for (const tb of e.tables ?? []) out.set(tb, e.name)
    return out
  }, [model])

  const addNodeFor = (table: SchemaTable) => {
    if (!model) return
    const generated = modelFromSchema([table]).entities[0]
    let name = generated.name
    let i = 2
    while (model.entities.some((e) => e.name.toLowerCase() === name.toLowerCase())) name = `${generated.name} ${i++}`
    change((cur) => ({ ...cur, entities: [...cur.entities, { ...generated, name }] }))
    setSelection({ kind: "node", name })
  }

  const addEmptyNode = () => {
    if (!model) return
    let i = model.entities.length + 1
    let name = t("data.model.newNode", { n: i })
    while (model.entities.some((e) => e.name === name)) name = t("data.model.newNode", { n: ++i })
    const center = svgRef.current ? toWorld(svgRef.current.getBoundingClientRect().left + svgRef.current.clientWidth / 2, svgRef.current.getBoundingClientRect().top + svgRef.current.clientHeight / 2) : { x: 400, y: 280 }
    setPositions((p) => ({ ...p, [name]: center }))
    change((cur) => ({ ...cur, entities: [...cur.entities, { name, description: "", synonyms: [], parent: "", tables: [], attributes: [] }] }))
    setSelection({ kind: "node", name })
  }

  const clickNode = (name: string) => {
    if (tool === "connect") {
      if (!connectFrom) {
        setConnectFrom(name)
        return
      }
      const from = connectFrom
      setConnectFrom(null)
      setTool("select")
      if (!model) return
      const rel = { name: "", from, to: name, cardinality: "many-to-one", description: "", via: "" }
      const via = viaChoices(rel, model, tables)
      const index = model.relations.length
      change((cur) => ({ ...cur, relations: [...cur.relations, { ...rel, name: from === name ? "related_to" : `has_${name.toLowerCase().replace(/[^a-z0-9]+/g, "_")}`, via: via[0] ?? "" }] }))
      setSelection({ kind: "rel", index })
      return
    }
    setSelection({ kind: "node", name })
  }

  const deleteSelected = () => {
    if (!selection) return
    if (selection.kind === "node") {
      change((cur) => ({
        ...cur,
        entities: cur.entities.filter((e) => e.name !== selection.name),
        relations: cur.relations.filter((r) => r.from !== selection.name && r.to !== selection.name),
      }))
    } else {
      change((cur) => ({ ...cur, relations: cur.relations.filter((_, i) => i !== selection.index) }))
    }
    setSelection(null)
  }

  const onPointerDownNode = (e: ReactPointerEvent, name: string) => {
    e.stopPropagation()
    if (tool !== "select") return
    const w = toWorld(e.clientX, e.clientY)
    const p = positions[name] ?? w
    drag.current = { kind: "node", name, dx: w.x - p.x, dy: w.y - p.y }
    ;(e.target as Element).setPointerCapture?.(e.pointerId)
  }
  const onPointerMove = (e: ReactPointerEvent) => {
    const d = drag.current
    if (!d) return
    if (d.kind === "node") {
      const w = toWorld(e.clientX, e.clientY)
      setPositions((p) => ({ ...p, [d.name]: { x: Math.round(w.x - d.dx), y: Math.round(w.y - d.dy) } }))
    } else {
      setView((v) => ({ ...v, x: d.vx + e.clientX - d.x, y: d.vy + e.clientY - d.y }))
    }
  }
  const onPointerUp = () => {
    if (drag.current?.kind === "node") {
      try {
        localStorage.setItem(layoutKey(projectPath), JSON.stringify(positions))
      } catch {
        // per-viewer convenience only
      }
    }
    drag.current = null
  }

  const zoomBy = (factor: number) => {
    const el = svgRef.current
    const cx = (el?.clientWidth ?? 800) / 2
    const cy = (el?.clientHeight ?? 500) / 2
    setView((v) => {
      const zoom = Math.max(0.25, Math.min(3, v.zoom * factor))
      return { zoom, x: cx - ((cx - v.x) / v.zoom) * zoom, y: cy - ((cy - v.y) / v.zoom) * zoom }
    })
  }

  const save = () => run("save", () => invoke("data_ontology_save", { projectPath, model, note: t("data.model.savedNote") }).then(() => t("data.ontology.saved")))
  const approveAndSync = () =>
    run("approve", async () => {
      if (!model) return
      await invoke("data_ontology_save", { projectPath, model, note: t("data.model.savedNote") })
      const r = await invoke<{ changes: string[]; tablesMapped: number }>("data_ontology_approve", { projectPath })
      const wanted = new Set(mappedConnectors(model))
      const started: string[] = []
      for (const c of connectors.filter((c) => wanted.has(c.connector))) {
        await invoke("connector_run", { projectPath, id: c.id })
        started.push(c.name)
      }
      return t("data.model.synced", { tables: r.tablesMapped, connectors: started.join(", ") || t("data.model.noConnectors") })
    })

  // ── Starting point ────────────────────────────────────────────────────
  if (!model) {
    const card = "flex flex-col gap-2 rounded-lg border p-4 text-left transition hover:border-primary hover:bg-accent/40 disabled:opacity-50"
    return (
      <div className="space-y-4">
        <h3 className="text-base font-semibold">{t("data.model.start")}</h3>
        {tables.length === 0 && <p className="text-xs text-muted-foreground">{t("data.ontology.scanFirst")}</p>}
        <div className="grid max-w-4xl gap-3 md:grid-cols-3">
          <button type="button" className={card} onClick={() => setModel(emptyOntology())}>
            <span className="flex items-center gap-2 text-sm font-medium">
              <CircleDot className="h-4 w-4" />
              {t("data.model.manual")}
            </span>
            <span className="text-xs text-muted-foreground">{t("data.model.manualHint")}</span>
          </button>
          <button
            type="button"
            className={card}
            disabled={tables.length === 0}
            onClick={() => {
              setModel(modelFromSchema(tables))
              setDirty(true)
            }}
          >
            <span className="flex items-center gap-2 text-sm font-medium">
              <Table2 className="h-4 w-4" />
              {t("data.model.fromSchema")}
            </span>
            <span className="text-xs text-muted-foreground">{t("data.model.fromSchemaHint")}</span>
          </button>
          <button
            type="button"
            className={card}
            disabled={tables.length === 0 || busy !== null}
            onClick={() => void run("propose", () => invoke("data_ontology_propose", { projectPath }).then(() => t("data.ontology.proposed")))}
          >
            <span className="flex items-center gap-2 text-sm font-medium">
              {busy === "propose" ? <Loader2 className="h-4 w-4 animate-spin" /> : <Sparkles className="h-4 w-4" />}
              {t("data.model.withAi")}
            </span>
            <span className="text-xs text-muted-foreground">{t("data.model.withAiHint")}</span>
            <span className="w-fit rounded bg-muted px-1.5 py-0.5 text-[10px] text-muted-foreground">{t("data.model.reviewAi")}</span>
          </button>
        </div>
      </div>
    )
  }

  const problems = ontologyProblems(model)
  const nodeState = new Map(model.entities.map((e) => [e.name, entityMapping(e, tables)]))
  const relStates = model.relations.map((r) => relationMapping(r, model, tables))
  const mappedCount = [...nodeState.values(), ...relStates].filter((s) => s === "mapped").length
  const total = model.entities.length + model.relations.length

  // Several relations between the same two nodes bend apart.
  const pairIndex = new Map<string, number>()
  const edges = model.relations.map((r, i) => {
    const k = [r.from, r.to].sort().join("|")
    const n = pairIndex.get(k) ?? 0
    pairIndex.set(k, n + 1)
    return { r, i, bend: n === 0 ? 0 : (n % 2 ? 1 : -1) * Math.ceil(n / 2) * 36 }
  })

  const selectedEntityIndex = selection?.kind === "node" ? model.entities.findIndex((e) => e.name === selection.name) : -1
  const selectedEntity = selectedEntityIndex >= 0 ? model.entities[selectedEntityIndex] : undefined
  const selectedRel = selection?.kind === "rel" ? model.relations[selection.index] : undefined

  return (
    <div className="flex h-[calc(100vh-230px)] min-h-[480px] flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <span className="mr-auto text-muted-foreground">
          {t("data.model.status", { mapped: mappedCount, total })}
          {draft && <span className="ml-2 rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px]">{t("data.ontology.draftOpen", { version: draft.version })}</span>}
          {dirty && <span className="ml-2 rounded-full bg-muted px-2 py-0.5 text-[11px]">{t("data.model.unsaved")}</span>}
        </span>
        <Button size="sm" variant="outline" className="h-7 text-xs" disabled={busy !== null} onClick={() => void save()}>
          {t("data.ontology.saveDraft")}
        </Button>
        <Button size="sm" className="h-7 text-xs" disabled={busy !== null || problems.length > 0 || model.entities.length === 0} onClick={() => void approveAndSync()}>
          {busy === "approve" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Check className="mr-1 h-3.5 w-3.5" />}
          {t("data.model.approveSync")}
        </Button>
        <Button
          size="sm"
          variant="ghost"
          className="h-7 text-xs"
          disabled={busy !== null}
          onClick={() =>
            void run("discard", async () => {
              if (draft) await invoke("data_ontology_discard", { projectPath })
              setModel(approved?.model ? { ...emptyOntology(), ...structuredClone(approved.model) } : null)
              setDirty(false)
              setSelection(null)
            })
          }
        >
          {t("data.ontology.discard")}
        </Button>
      </div>

      <div className="flex min-h-0 flex-1 overflow-hidden rounded-md border">
        {/* Data source: scanned tables and their columns. */}
        <aside className="w-60 shrink-0 overflow-y-auto border-r p-2 text-xs">
          <KeySuggestions keys={keys} busy={busy} run={run} projectPath={projectPath} />
          <div className="mb-1 mt-3 font-medium">{t("data.model.dataSource")}</div>
          {tables.map((tb) => {
            const key = tableKey(tb)
            const owner = tableOwner.get(key)
            const open = openTables.has(key)
            return (
              <div key={key} className="py-0.5">
                <div className="flex items-center gap-1">
                  <button
                    type="button"
                    className="flex min-w-0 flex-1 items-center gap-1 text-left hover:text-foreground"
                    onClick={() => setOpenTables((s) => (s.has(key) ? new Set([...s].filter((x) => x !== key)) : new Set([...s, key])))}
                  >
                    {open ? <ChevronDown className="h-3 w-3 shrink-0" /> : <ChevronRight className="h-3 w-3 shrink-0" />}
                    <span className="truncate font-mono" title={key}>
                      {tb.table}
                    </span>
                  </button>
                  {owner ? (
                    <button type="button" title={t("data.model.mappedTo", { name: owner })} onClick={() => setSelection({ kind: "node", name: owner })}>
                      <Check className="h-3.5 w-3.5 text-emerald-600" />
                    </button>
                  ) : (
                    <button type="button" title={t("data.model.addTable")} aria-label={t("data.model.addTable")} onClick={() => addNodeFor(tb)}>
                      <Plus className="h-3.5 w-3.5 text-muted-foreground hover:text-foreground" />
                    </button>
                  )}
                </div>
                {open && (
                  <ul className="ml-4 mt-0.5 space-y-0.5 text-muted-foreground">
                    {(tb.info.columns ?? []).map((c) => (
                      <li key={c.name} className="truncate font-mono">
                        {c.name}
                        {(tb.info.primaryKey ?? []).includes(c.name) && <span className="ml-1 text-[9px] text-amber-600">PK</span>}
                        {(tb.info.foreignKeys ?? []).some((f) => f.columns.includes(c.name)) && (
                          <span className="ml-1 text-[9px] text-sky-600">
                            FK{(tb.info.foreignKeys ?? []).some((f) => f.inferred && f.columns.includes(c.name)) ? ` (${t("data.model.guessed")})` : ""}
                          </span>
                        )}
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )
          })}
        </aside>

        {/* Canvas */}
        <div className="relative min-w-0 flex-1 bg-muted/20">
          <svg
            ref={svgRef}
            className={`h-full w-full touch-none select-none ${tool === "connect" ? "cursor-crosshair" : "cursor-grab"}`}
            onPointerDown={(e) => {
              if (e.target === svgRef.current) {
                drag.current = { kind: "pan", x: e.clientX, y: e.clientY, vx: view.x, vy: view.y }
                setSelection(null)
                setConnectFrom(null)
              }
            }}
            onPointerMove={onPointerMove}
            onPointerUp={onPointerUp}
            onPointerLeave={onPointerUp}
          >
            <defs>
              <marker id="model-arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
                <path d="M0,0 L10,5 L0,10 z" className="fill-muted-foreground" />
              </marker>
            </defs>
            <g transform={`translate(${view.x},${view.y}) scale(${view.zoom})`}>
              {edges.map(({ r, i, bend }) => {
                const a = positions[r.from]
                const b = positions[r.to]
                if (!a || !b) return null
                const state = relStates[i]
                const selected = selection?.kind === "rel" && selection.index === i
                const stroke = selected ? "stroke-primary" : "stroke-muted-foreground/70"
                let d: string
                let mid: Point
                if (r.from === r.to) {
                  d = `M ${a.x + RADIUS * 0.7} ${a.y - RADIUS * 0.7} C ${a.x + 90} ${a.y - 90}, ${a.x + 90} ${a.y + 40}, ${a.x + RADIUS} ${a.y + 6}`
                  mid = { x: a.x + 72, y: a.y - 20 }
                } else {
                  const dx = b.x - a.x
                  const dy = b.y - a.y
                  const len = Math.hypot(dx, dy) || 1
                  const [ux, uy] = [dx / len, dy / len]
                  const [nx, ny] = [-uy, ux]
                  const s = { x: a.x + ux * RADIUS, y: a.y + uy * RADIUS }
                  const e2 = { x: b.x - ux * (RADIUS + 4), y: b.y - uy * (RADIUS + 4) }
                  const c = { x: (a.x + b.x) / 2 + nx * bend, y: (a.y + b.y) / 2 + ny * bend }
                  d = `M ${s.x} ${s.y} Q ${c.x} ${c.y} ${e2.x} ${e2.y}`
                  mid = { x: (s.x + 2 * c.x + e2.x) / 4, y: (s.y + 2 * c.y + e2.y) / 4 }
                }
                return (
                  <g key={i} className="cursor-pointer" onPointerDown={(e) => e.stopPropagation()} onClick={() => setSelection({ kind: "rel", index: i })}>
                    <path d={d} fill="none" strokeWidth={14} className="stroke-transparent" />
                    <path d={d} fill="none" strokeWidth={selected ? 2.2 : 1.4} className={stroke} strokeDasharray={state === "mapped" ? undefined : "5 4"} markerEnd="url(#model-arrow)" />
                    <text x={mid.x} y={mid.y - 4} textAnchor="middle" className="fill-muted-foreground text-[9px] uppercase tracking-wide">
                      {r.name || "?"}
                    </text>
                    <MappingBadge state={state} x={mid.x + Math.min(60, (r.name || "?").length * 3 + 8)} y={mid.y - 7} small />
                  </g>
                )
              })}
              {model.entities.map((e) => {
                const p = positions[e.name]
                if (!p) return null
                const selected = selection?.kind === "node" && selection.name === e.name
                const pending = connectFrom === e.name
                const state = nodeState.get(e.name) ?? "unmapped"
                return (
                  <g
                    key={e.name}
                    transform={`translate(${p.x},${p.y})`}
                    className={tool === "connect" ? "cursor-crosshair" : "cursor-pointer"}
                    onPointerDown={(ev) => onPointerDownNode(ev, e.name)}
                    onClick={() => clickNode(e.name)}
                  >
                    <circle
                      r={RADIUS}
                      fill={colorFor(e.name)}
                      fillOpacity={state === "unmapped" ? 0.35 : 0.9}
                      strokeWidth={selected || pending ? 3 : 1}
                      strokeDasharray={state === "unmapped" ? "4 3" : undefined}
                      className={selected || pending ? "stroke-primary" : "stroke-foreground/30"}
                    />
                    {labelLines(e.name || "?").map((line, k, all) => (
                      <text key={k} y={(k - (all.length - 1) / 2) * 12 + 4} textAnchor="middle" className="pointer-events-none fill-slate-900 text-[10px] font-medium">
                        {line}
                      </text>
                    ))}
                    <MappingBadge state={state} x={RADIUS * 0.72} y={-RADIUS * 0.9} />
                  </g>
                )
              })}
            </g>
          </svg>
          {model.entities.length === 0 && (
            <p className="pointer-events-none absolute inset-x-0 top-1/3 text-center text-xs text-muted-foreground">{t("data.model.emptyCanvas")}</p>
          )}
          {tool === "connect" && (
            <div className="absolute left-1/2 top-3 -translate-x-1/2 rounded-md border bg-background px-3 py-1 text-xs shadow">
              {connectFrom ? t("data.model.connectTo", { name: connectFrom }) : t("data.model.connectFrom")}
            </div>
          )}
          <div className="absolute bottom-3 left-1/2 flex -translate-x-1/2 items-center gap-0.5 rounded-md border bg-background p-1 shadow-sm">
            <ToolButton label={t("data.model.addNode")} onClick={addEmptyNode} icon={<Plus className="h-4 w-4" />} />
            <ToolButton
              label={t("data.model.addRelationship")}
              active={tool === "connect"}
              onClick={() => {
                setTool(tool === "connect" ? "select" : "connect")
                setConnectFrom(null)
              }}
              icon={<ArrowRightLeft className="h-4 w-4" />}
              disabled={model.entities.length === 0}
            />
            <ToolButton label={t("data.model.select")} active={tool === "select"} onClick={() => setTool("select")} icon={<MousePointer2 className="h-4 w-4" />} />
            <span className="mx-1 h-5 w-px bg-border" />
            <ToolButton label={t("data.model.zoomIn")} onClick={() => zoomBy(1.2)} icon={<ZoomIn className="h-4 w-4" />} />
            <ToolButton label={t("data.model.zoomOut")} onClick={() => zoomBy(1 / 1.2)} icon={<ZoomOut className="h-4 w-4" />} />
            <ToolButton label={t("data.model.fit")} onClick={fit} icon={<Maximize className="h-4 w-4" />} />
            <span className="mx-1 h-5 w-px bg-border" />
            <ToolButton label={t("data.model.delete")} onClick={deleteSelected} icon={<Trash2 className="h-4 w-4" />} disabled={!selection} />
          </div>
        </div>

        {/* Mapping panel */}
        <aside className="w-80 shrink-0 overflow-y-auto border-l p-3 text-xs">
          {selectedEntity ? (
            <NodePanel
              entity={selectedEntity}
              state={nodeState.get(selectedEntity.name) ?? "unmapped"}
              tables={tables}
              tableOwner={tableOwner}
              onRename={(name) => {
                const old = selectedEntity.name
                change((cur) => renameEntity(cur, selectedEntityIndex, name))
                setPositions((p) => {
                  const { [old]: pos, ...rest } = p
                  return pos ? { ...rest, [name]: pos } : rest
                })
                setSelection({ kind: "node", name })
              }}
              onChange={(patch) => change((cur) => ({ ...cur, entities: cur.entities.map((x, j) => (j === selectedEntityIndex ? { ...x, ...patch } : x)) }))}
            />
          ) : selectedRel && selection?.kind === "rel" ? (
            <RelationPanel
              relation={selectedRel}
              state={relStates[selection.index]}
              names={names}
              choices={viaChoices(selectedRel, model, tables)}
              allKeys={fkChoices(tables)}
              onChange={(patch) => change((cur) => ({ ...cur, relations: cur.relations.map((x, j) => (j === selection.index ? { ...x, ...patch } : x)) }))}
            />
          ) : (
            <div className="space-y-3">
              <p className="pt-6 text-center text-muted-foreground">{t("data.model.selectHint")}</p>
              <ul className="space-y-1 text-muted-foreground">
                <li className="flex items-center gap-2">
                  <MappingIcon state="mapped" /> {t("data.model.legendMapped")}
                </li>
                <li className="flex items-center gap-2">
                  <MappingIcon state="partial" /> {t("data.model.legendPartial")}
                </li>
                <li className="flex items-center gap-2">
                  <MappingIcon state="unmapped" /> {t("data.model.legendUnmapped")}
                </li>
              </ul>
              {problems.length > 0 && (
                <ul className="list-disc space-y-0.5 rounded-md bg-destructive/10 py-2 pl-6 pr-3 text-destructive">
                  {problems.map((p) => (
                    <li key={p}>{p}</li>
                  ))}
                </ul>
              )}
              <p className="text-muted-foreground">{t("data.model.syncHint")}</p>
            </div>
          )}
        </aside>
      </div>
    </div>
  )
}

function ToolButton({ label, icon, onClick, active, disabled }: { label: string; icon: React.ReactNode; onClick: () => void; active?: boolean; disabled?: boolean }) {
  return (
    <button
      type="button"
      title={label}
      aria-label={label}
      disabled={disabled}
      onClick={onClick}
      className={`rounded p-1.5 disabled:opacity-40 ${active ? "bg-primary text-primary-foreground" : "hover:bg-accent"}`}
    >
      {icon}
    </button>
  )
}

function MappingBadge({ state, x, y, small }: { state: MappingState; x: number; y: number; small?: boolean }) {
  if (state === "unmapped") return null
  const r = small ? 5 : 7
  return (
    <g transform={`translate(${x},${y})`} className="pointer-events-none">
      <circle r={r} className={state === "mapped" ? "fill-emerald-600" : "fill-amber-500"} />
      {state === "mapped" ? (
        <path d={`M ${-r * 0.5} 0 L ${-r * 0.1} ${r * 0.4} L ${r * 0.55} ${-r * 0.4}`} fill="none" stroke="white" strokeWidth={small ? 1.4 : 1.8} />
      ) : (
        <circle r={r * 0.3} fill="white" />
      )}
    </g>
  )
}

function MappingIcon({ state }: { state: MappingState }) {
  if (state === "mapped") return <span className="inline-flex h-3.5 w-3.5 items-center justify-center rounded-full bg-emerald-600 text-white"><Check className="h-2.5 w-2.5" /></span>
  if (state === "partial") return <span className="inline-block h-3.5 w-3.5 rounded-full bg-amber-500" />
  return <span className="inline-block h-3.5 w-3.5 rounded-full border border-dashed border-muted-foreground" />
}

function NodePanel({
  entity,
  state,
  tables,
  tableOwner,
  onRename,
  onChange,
}: {
  entity: OntologyModel["entities"][number]
  state: MappingState
  tables: SchemaTable[]
  tableOwner: Map<string, string>
  onRename: (name: string) => void
  onChange: (patch: Partial<OntologyModel["entities"][number]>) => void
}) {
  const { t } = useTranslation()
  const [name, setName] = useState(entity.name)
  useEffect(() => setName(entity.name), [entity.name])
  const mainKey = (entity.tables ?? [])[0] ?? ""
  const main = tables.find((tb) => tableKey(tb) === mainKey)
  const attrs = entity.attributes ?? []
  const has = (col: string) => attrs.some((a) => a.column === col)
  const setTable = (key: string) => {
    const tb = tables.find((x) => tableKey(x) === key)
    const rest = (entity.tables ?? []).filter((x) => x !== mainKey && x !== key)
    onChange({
      tables: key ? [key, ...rest] : rest,
      attributes: tb ? (tb.info.columns ?? []).slice(0, 40).map((c) => ({ name: tb.columns?.[c.name]?.businessName || c.name, description: "", column: `${key}.${c.name}` })) : [],
    })
  }
  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between">
        <span className="text-[10px] uppercase tracking-wide text-muted-foreground">{t("data.model.node")}</span>
        <span className="flex items-center gap-1 text-muted-foreground">
          <MappingIcon state={state} /> {t(`data.model.state.${state}`)}
        </span>
      </div>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.model.label")}</span>
        <Input className="h-8 text-xs" value={name} onChange={(e) => setName(e.target.value)} onBlur={() => name.trim() && name !== entity.name && onRename(name.trim())} />
      </label>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.description")}</span>
        <Input className="h-8 text-xs" value={entity.description ?? ""} onChange={(e) => onChange({ description: e.target.value })} />
      </label>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.model.table")}</span>
        <select className="h-8 w-full rounded-md border bg-background px-2 text-xs" value={mainKey} onChange={(e) => setTable(e.target.value)}>
          <option value="">{t("data.model.noTable")}</option>
          {tables.map((tb) => {
            const key = tableKey(tb)
            const owner = tableOwner.get(key)
            return (
              <option key={key} value={key} disabled={Boolean(owner && owner !== entity.name)}>
                {key}
                {owner && owner !== entity.name ? ` (${owner})` : ""}
              </option>
            )
          })}
        </select>
      </label>
      {main && (
        <div className="space-y-1">
          <div className="flex items-center justify-between">
            <span className="text-muted-foreground">{t("data.model.properties", { count: attrs.filter((a) => a.column).length })}</span>
            <span className="space-x-2">
              <button type="button" className="text-primary hover:underline" onClick={() => setTable(mainKey)}>
                {t("data.model.all")}
              </button>
              <button type="button" className="text-primary hover:underline" onClick={() => onChange({ attributes: [] })}>
                {t("data.model.none")}
              </button>
            </span>
          </div>
          <ul className="max-h-72 space-y-0.5 overflow-y-auto rounded-md border p-1.5">
            {(main.info.columns ?? []).map((c) => {
              const col = `${mainKey}.${c.name}`
              const attr = attrs.find((a) => a.column === col)
              return (
                <li key={c.name} className="flex items-center gap-1.5">
                  <input
                    type="checkbox"
                    className="h-3.5 w-3.5"
                    checked={has(col)}
                    onChange={(e) =>
                      onChange({
                        attributes: e.target.checked
                          ? [...attrs, { name: main.columns?.[c.name]?.businessName || c.name, description: "", column: col }]
                          : attrs.filter((a) => a.column !== col),
                      })
                    }
                  />
                  <span className="min-w-0 flex-1 truncate font-mono" title={c.type}>
                    {c.name}
                  </span>
                  {(main.info.primaryKey ?? []).includes(c.name) && <span className="text-[9px] text-amber-600">PK</span>}
                  {attr && attr.name !== c.name && <span className="truncate text-[10px] text-muted-foreground">{attr.name}</span>}
                </li>
              )
            })}
          </ul>
        </div>
      )}
    </div>
  )
}

function RelationPanel({
  relation,
  state,
  names,
  choices,
  allKeys,
  onChange,
}: {
  relation: OntologyModel["relations"][number]
  state: MappingState
  names: string[]
  choices: string[]
  allKeys: string[]
  onChange: (patch: Partial<OntologyModel["relations"][number]>) => void
}) {
  const { t } = useTranslation()
  const select = "h-8 w-full rounded-md border bg-background px-2 text-xs"
  const others = allKeys.filter((k) => !choices.includes(k))
  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between">
        <span className="text-[10px] uppercase tracking-wide text-muted-foreground">{t("data.model.relationship")}</span>
        <span className="flex items-center gap-1 text-muted-foreground">
          <MappingIcon state={state} /> {t(`data.model.state.${state}`)}
        </span>
      </div>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.model.type")}</span>
        <Input className="h-8 font-mono text-xs" value={relation.name} onChange={(e) => onChange({ name: e.target.value })} />
      </label>
      <div className="grid grid-cols-2 gap-2">
        <label className="block space-y-1">
          <span className="text-muted-foreground">{t("data.model.from")}</span>
          <select className={select} value={relation.from} onChange={(e) => onChange({ from: e.target.value })}>
            {names.map((n) => (
              <option key={n}>{n}</option>
            ))}
          </select>
        </label>
        <label className="block space-y-1">
          <span className="text-muted-foreground">{t("data.model.to")}</span>
          <select className={select} value={relation.to} onChange={(e) => onChange({ to: e.target.value })}>
            {names.map((n) => (
              <option key={n}>{n}</option>
            ))}
          </select>
        </label>
      </div>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.model.cardinality")}</span>
        <select className={select} value={relation.cardinality ?? ""} onChange={(e) => onChange({ cardinality: e.target.value })}>
          {CARDINALITIES.map((c) => (
            <option key={c} value={c}>
              {t(`data.ontology.cardinality.${c}`)}
            </option>
          ))}
        </select>
      </label>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.model.key")}</span>
        <select className={select} value={relation.via ?? ""} onChange={(e) => onChange({ via: e.target.value })}>
          <option value="">{t("data.ontology.noVia")}</option>
          {choices.length > 0 && (
            <optgroup label={t("data.model.keysBetween")}>
              {choices.map((c) => (
                <option key={c} value={c}>
                  {c}
                </option>
              ))}
            </optgroup>
          )}
          {others.length > 0 && (
            <optgroup label={t("data.model.otherKeys")}>
              {others.map((c) => (
                <option key={c} value={c}>
                  {c}
                </option>
              ))}
            </optgroup>
          )}
        </select>
      </label>
      <p className="text-muted-foreground">{state === "mapped" ? t("data.model.relMappedHint") : t("data.model.relUnmappedHint")}</p>
      <label className="block space-y-1">
        <span className="text-muted-foreground">{t("data.description")}</span>
        <Input className="h-8 text-xs" value={relation.description ?? ""} onChange={(e) => onChange({ description: e.target.value })} />
      </label>
    </div>
  )
}

function KeySuggestions({ keys, busy, run, projectPath }: { keys: KeyGuess[]; busy: string | null; run: Run; projectPath: string }) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(true)
  const suggested = keys.filter((k) => k.status === "suggested")
  const accepted = keys.filter((k) => k.status === "accepted").length
  const review = (k: KeyGuess, status: KeyGuess["status"]) =>
    run(`key-${k.table}.${k.column}`, () =>
      invoke("data_keys_review", { projectPath, connector: k.connector, table: k.table, column: k.column, refTable: k.refTable, status }).then(() => undefined),
    )
  const infer = (ai: boolean) =>
    run(ai ? "keys-ai" : "keys", async () => {
      const r = await invoke<{ suggested: number; fromNames: number; fromAi: number }>("data_keys_infer", { projectPath, ai })
      return t("data.model.keysFound", { count: r.suggested, names: r.fromNames, ai: r.fromAi })
    })
  return (
    <div className="space-y-1.5 rounded-md border p-2">
      <div className="flex items-center justify-between">
        <button type="button" className="flex items-center gap-1 font-medium" onClick={() => setOpen((v) => !v)}>
          {open ? <ChevronDown className="h-3 w-3" /> : <ChevronRight className="h-3 w-3" />}
          {t("data.model.suggestedKeys", { count: suggested.length })}
        </button>
        {accepted > 0 && <span className="text-[10px] text-muted-foreground">{t("data.model.acceptedKeys", { count: accepted })}</span>}
      </div>
      {open && (
        <>
          <p className="text-[10px] text-muted-foreground">{t("data.model.keysHint")}</p>
          <div className="flex gap-1">
            <Button size="sm" variant="outline" className="h-6 flex-1 px-1 text-[10px]" disabled={busy !== null} onClick={() => void infer(false)}>
              {busy === "keys" ? <Loader2 className="mr-1 h-3 w-3 animate-spin" /> : <Wand2 className="mr-1 h-3 w-3" />}
              {t("data.model.guessByNames")}
            </Button>
            <Button size="sm" variant="outline" className="h-6 flex-1 px-1 text-[10px]" disabled={busy !== null} onClick={() => void infer(true)}>
              {busy === "keys-ai" ? <Loader2 className="mr-1 h-3 w-3 animate-spin" /> : <Sparkles className="mr-1 h-3 w-3" />}
              {t("data.model.guessWithAi")}
            </Button>
          </div>
          <ul className="max-h-56 space-y-1 overflow-y-auto">
            {suggested.map((k) => (
              <li key={`${k.connector}/${k.table}.${k.column}>${k.refTable}`} className="rounded border px-1.5 py-1" title={k.reason}>
                <div className="flex items-start gap-1">
                  <span className="min-w-0 flex-1 break-all font-mono text-[10px]">
                    {k.table}.{k.column} → {k.refTable}.{k.refColumn}
                  </span>
                  <button type="button" aria-label={t("data.model.accept")} title={t("data.model.accept")} disabled={busy !== null} onClick={() => void review(k, "accepted")}>
                    <Check className="h-3.5 w-3.5 text-emerald-600" />
                  </button>
                  <button type="button" aria-label={t("data.model.reject")} title={t("data.model.reject")} disabled={busy !== null} onClick={() => void review(k, "rejected")}>
                    <X className="h-3.5 w-3.5 text-muted-foreground" />
                  </button>
                </div>
                <div className="text-[10px] text-muted-foreground">
                  {Math.round(k.confidence * 100)}% · {t(`data.model.keySource.${k.source.replace("+", "_")}`, { defaultValue: k.source })} · {k.reason}
                </div>
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  )
}
