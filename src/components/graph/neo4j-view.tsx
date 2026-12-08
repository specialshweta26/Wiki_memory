import { useCallback, useEffect, useMemo, useState } from "react"
import { useTranslation } from "react-i18next"
import { invoke } from "@tauri-apps/api/core"
import { ExternalLink, Loader2, Play, RefreshCw } from "lucide-react"
import { Button } from "@/components/ui/button"
import { useWikiStore } from "@/stores/wiki-store"
import { EntityTypeLegend, FactGraphCanvas, type FactGraphEdge, type FactGraphNode } from "@/components/graph/fact-graph-canvas"

interface Neo4jStatus {
  mode: string
  state: "off" | "starting" | "ready" | "unavailable"
  message: string
  browser?: string | null
  canQuery: boolean
  project: { enabled: boolean; lastSyncedAt?: string | null; nodes?: number; relationships?: number; error?: string }
}

interface GraphNode {
  id: string
  labels: string[]
  properties: Record<string, unknown>
}

interface GraphRel {
  id: string
  type: string
  startNode: string
  endNode: string
  properties: Record<string, unknown>
}

interface QueryResult {
  columns: string[]
  rows: unknown[][]
  truncated: boolean
  ms: number
  graph: { nodes: GraphNode[]; relationships: GraphRel[] }
}

const EXAMPLES: { key: string; cypher: string }[] = [
  { key: "overview", cypher: "MATCH (n:Entity {project: $project})-[r]->(m)\nRETURN n, r, m\nLIMIT 100" },
  { key: "types", cypher: "MATCH (n:Entity {project: $project})\nRETURN n.type AS type, count(*) AS nodes\nORDER BY nodes DESC" },
  { key: "relationships", cypher: "MATCH (:Entity {project: $project})-[r]->()\nRETURN type(r) AS relationship, count(*) AS count\nORDER BY count DESC" },
  { key: "connected", cypher: "MATCH (n:Entity {project: $project})\nRETURN n.name AS name, n.type AS type, COUNT { (n)--() } AS links\nORDER BY links DESC\nLIMIT 20" },
  {
    key: "path",
    cypher:
      "MATCH (a:Entity {project: $project, name: 'First name'}), (b:Entity {project: $project, name: 'Second name'})\nMATCH p = shortestPath((a)-[*..6]-(b))\nRETURN p",
  },
]

function cell(value: unknown): string {
  if (value === null || value === undefined) return ""
  if (typeof value === "object") {
    const v = value as Record<string, unknown>
    if (typeof v.name === "string") return v.name
    if (typeof v.text === "string") return v.text
    if (typeof v.statement === "string") return v.statement
    return JSON.stringify(value)
  }
  return String(value)
}

/**
 * Graph → Cypher: the project's knowledge graph copied into the Neo4j
 * Community instance that runs beside the server, with a read-only Cypher
 * console (server/neo4j.rs).
 */
export function Neo4jView() {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const [status, setStatus] = useState<Neo4jStatus | null>(null)
  const [busy, setBusy] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [cypher, setCypher] = useState(EXAMPLES[0].cypher)
  const [result, setResult] = useState<QueryResult | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      setStatus(await invoke<Neo4jStatus>("neo4j_status", { projectPath }))
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }, [projectPath])

  useEffect(() => {
    void refresh()
  }, [refresh])

  // Poll while Neo4j is starting.
  useEffect(() => {
    if (status?.state !== "starting") return
    const timer = setInterval(() => void refresh(), 3000)
    return () => clearInterval(timer)
  }, [status?.state, refresh])

  const act = async (key: string, fn: () => Promise<unknown>) => {
    setBusy(key)
    setError(null)
    try {
      await fn()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(null)
      void refresh()
    }
  }

  const runQuery = () =>
    act("query", async () => {
      setResult(await invoke<QueryResult>("neo4j_query", { projectPath, cypher }))
    })

  const { nodes, edges } = useMemo(() => {
    const g = result?.graph
    if (!g) return { nodes: [] as FactGraphNode[], edges: [] as FactGraphEdge[] }
    const nodes: FactGraphNode[] = g.nodes.map((n) => {
      const p = n.properties
      const isValue = n.labels.includes("Value")
      return {
        id: n.id,
        label: String(p.name ?? p.text ?? n.labels.find((l) => l !== "Entity") ?? n.id).slice(0, 40),
        type: isValue ? "value" : String(p.type ?? n.labels.find((l) => l !== "Entity") ?? "other").toLowerCase(),
      }
    })
    const ids = new Set(nodes.map((n) => n.id))
    const edges: FactGraphEdge[] = g.relationships
      .filter((r) => ids.has(r.startNode) && ids.has(r.endNode))
      .map((r) => ({ id: r.id, source: r.startNode, target: r.endNode, label: r.type.toLowerCase().replace(/_/g, " ") }))
    return { nodes, edges }
  }, [result])

  if (!projectPath) return null
  const state = status?.state ?? "starting"
  const tone =
    state === "ready" ? "bg-emerald-500/15 text-emerald-800 dark:text-emerald-200" : state === "starting" ? "bg-amber-500/15 text-amber-800 dark:text-amber-200" : "bg-muted text-muted-foreground"
  const project = status?.project

  return (
    <div className="flex h-full min-h-0 flex-col gap-3 overflow-y-auto p-4 text-sm">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="font-semibold">{t("graph.neo4j.title")}</h2>
        <span className={`rounded-full px-2 py-0.5 text-[11px] ${tone}`}>{t(`graph.neo4j.state.${state}`)}</span>
        {status?.message && <span className="text-xs text-muted-foreground">{status.message}</span>}
        <span className="ml-auto flex items-center gap-1">
          {status?.browser && state === "ready" && (
            <a className="inline-flex items-center gap-1 text-xs text-primary hover:underline" href={status.browser} target="_blank" rel="noreferrer">
              <ExternalLink className="h-3.5 w-3.5" />
              {t("graph.neo4j.openBrowser")}
            </a>
          )}
          <Button variant="ghost" size="sm" className="h-7" onClick={() => void refresh()} aria-label={t("graph.neo4j.refresh")}>
            <RefreshCw className="h-3.5 w-3.5" />
          </Button>
        </span>
      </div>
      <p className="max-w-3xl text-xs text-muted-foreground">{t("graph.neo4j.intro")}</p>

      {state !== "off" && (
        <section className="flex flex-wrap items-center gap-3 rounded-md border p-3 text-xs">
          <label className="flex items-center gap-2 font-medium">
            <input
              type="checkbox"
              className="h-4 w-4"
              checked={Boolean(project?.enabled)}
              disabled={busy !== null}
              onChange={(e) => void act("set", () => invoke("neo4j_set", { projectPath, enabled: e.target.checked }))}
            />
            {t("graph.neo4j.syncProject")}
          </label>
          {project?.enabled && (
            <>
              <span className="text-muted-foreground">
                {project.lastSyncedAt
                  ? t("graph.neo4j.synced", { nodes: project.nodes ?? 0, relationships: project.relationships ?? 0, when: new Date(project.lastSyncedAt).toLocaleString() })
                  : t("graph.neo4j.notSynced")}
              </span>
              <Button size="sm" variant="outline" className="h-7 text-xs" disabled={busy !== null || state !== "ready"} onClick={() => void act("sync", () => invoke("neo4j_sync", { projectPath }))}>
                {busy === "sync" || busy === "set" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <RefreshCw className="mr-1 h-3.5 w-3.5" />}
                {t("graph.neo4j.syncNow")}
              </Button>
            </>
          )}
          {project?.error && <span className="text-destructive">{project.error}</span>}
          <p className="w-full text-muted-foreground">{t("graph.neo4j.syncHint")}</p>
        </section>
      )}

      {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}

      {status && !status.canQuery ? (
        <p className="text-xs text-muted-foreground">{t("graph.neo4j.adminsOnly")}</p>
      ) : (
        state === "ready" && (
          <section className="space-y-2">
            <div className="flex flex-wrap gap-1">
              {EXAMPLES.map((e) => (
                <button key={e.key} type="button" className="rounded-full border px-2 py-0.5 text-[11px] hover:bg-accent" onClick={() => setCypher(e.cypher)}>
                  {t(`graph.neo4j.examples.${e.key}`)}
                </button>
              ))}
            </div>
            <textarea
              className="h-32 w-full rounded-md border bg-background p-2 font-mono text-xs"
              value={cypher}
              spellCheck={false}
              onChange={(e) => setCypher(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                  e.preventDefault()
                  void runQuery()
                }
              }}
            />
            <div className="flex items-center gap-2 text-xs text-muted-foreground">
              <Button size="sm" className="h-7 text-xs" disabled={busy !== null || !cypher.trim()} onClick={() => void runQuery()}>
                {busy === "query" ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Play className="mr-1 h-3.5 w-3.5" />}
                {t("graph.neo4j.run")}
              </Button>
              <span>{t("graph.neo4j.readOnly")}</span>
              {result && (
                <span className="ml-auto">
                  {t("graph.neo4j.rows", { count: result.rows.length, ms: result.ms })}
                  {result.truncated && ` · ${t("graph.neo4j.truncated")}`}
                </span>
              )}
            </div>
            {nodes.length > 0 && (
              <>
                <FactGraphCanvas className="h-[420px]" nodes={nodes} edges={edges} />
                <EntityTypeLegend types={nodes.map((n) => n.type)} />
              </>
            )}
            {result && result.rows.length > 0 && (
              <div className="max-h-80 overflow-auto rounded-md border">
                <table className="w-full text-xs">
                  <thead className="sticky top-0 bg-muted">
                    <tr>
                      {result.columns.map((c) => (
                        <th key={c} className="px-2 py-1 text-left font-medium">
                          {c}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {result.rows.map((row, i) => (
                      <tr key={i} className="border-t">
                        {row.map((v, j) => (
                          <td key={j} className="max-w-xs truncate px-2 py-1" title={cell(v)}>
                            {cell(v)}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </section>
        )
      )}
    </div>
  )
}
