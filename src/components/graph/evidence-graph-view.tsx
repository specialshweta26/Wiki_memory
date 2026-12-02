import { useCallback, useEffect, useMemo, useState } from "react"
import { useTranslation } from "react-i18next"
import { invoke, convertFileSrc } from "@tauri-apps/api/core"
import { Search, Maximize2 } from "lucide-react"
import { useWikiStore } from "@/stores/wiki-store"
import { Input } from "@/components/ui/input"
import { Button } from "@/components/ui/button"
import {
  EntityTypeLegend,
  FactGraphCanvas,
  type FactGraphEdge,
  type FactGraphNode,
} from "@/components/graph/fact-graph-canvas"

interface EvidenceRef {
  sourcePath: string
  chunkIndex: number
  page?: number | null
  quote: string
  mediaPath?: string | null
  retired?: boolean
}

interface NeighborhoodNode {
  id: number
  name: string
  entityType: string
  mentions: number
  description: string
  focus: boolean
}

interface NeighborhoodEdge {
  id: number
  recordedFrom?: string | null
  invalidAt?: string | null
  source: number
  target?: number | null
  value?: string | null
  predicate: string
  statement: string
  date?: string | null
  evidence: EvidenceRef[]
}

interface Neighborhood {
  nodes: NeighborhoodNode[]
  edges: NeighborhoodEdge[]
}

type MapLevel = "fields" | "clusters" | "categories" | "entities"

interface AtlasExample {
  id: number
  name: string
}

interface AtlasCategory {
  name: string
  count: number
  examples: AtlasExample[]
}

interface AtlasCluster {
  id: number
  name: string
  summary: string
  categories: AtlasCategory[]
}

interface AtlasField {
  id: number
  name: string
  summary: string
  role: string
  clusters: AtlasCluster[]
}

interface Atlas {
  named: boolean
  fields: AtlasField[]
}

type Selection = { kind: "edge"; id: number } | { kind: "node"; id: number } | null

function fileName(path: string): string {
  return path.split("/").pop() ?? path
}

/**
 * Explore the evidence-backed knowledge graph: entities and the facts that
 * connect them, each fact cited to its passage, page and (for figures) image.
 */
export function EvidenceGraphView() {
  const { t } = useTranslation()
  const project = useWikiStore((s) => s.project)
  const openPathInPreview = useWikiStore((s) => s.openPathInPreview)
  const [query, setQuery] = useState("")
  const [graph, setGraph] = useState<Neighborhood | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [selection, setSelection] = useState<Selection>(null)
  const [hiddenTypes, setHiddenTypes] = useState<Set<string>>(new Set())
  const [showHistory, setShowHistory] = useState(false)
  const [lastArgs, setLastArgs] = useState<{ query?: string; entityId?: number }>({})
  const [level, setLevel] = useState<MapLevel>("entities")
  const [atlas, setAtlas] = useState<Atlas | null>(null)
  const [fieldId, setFieldId] = useState<number | null>(null)
  const [clusterId, setClusterId] = useState<number | null>(null)
  const [naming, setNaming] = useState(false)

  const load = useCallback(
    async (args: { query?: string; entityId?: number }, history = showHistory) => {
      if (!project) return
      setLastArgs(args)
      setLoading(true)
      setError(null)
      try {
        const result = await invoke<Neighborhood>("kg_neighborhood", {
          projectPath: project.path,
          query: args.query || null,
          entityId: args.entityId ?? null,
          limit: 200,
          includeHistory: history,
        })
        setGraph(result)
        setSelection(null)
      } catch (err) {
        setError(err instanceof Error ? err.message : String(err))
      } finally {
        setLoading(false)
      }
    },
    [project, showHistory],
  )

  useEffect(() => {
    void load({})
  }, [load])

  useEffect(() => {
    if (!project) return
    let cancelled = false
    invoke<Atlas>("kg_atlas", { projectPath: project.path })
      .then((result) => {
        if (cancelled) return
        setAtlas(result)
        if (result.fields.length > 0) setLevel("fields")
      })
      .catch(() => {
        if (!cancelled) setAtlas(null)
      })
    return () => {
      cancelled = true
    }
  }, [project])

  const nameMap = async () => {
    if (!project) return
    setNaming(true)
    setError(null)
    try {
      const result = await invoke<Atlas>("kg_arrange", { projectId: project.id, projectPath: project.path })
      setAtlas(result)
      setFieldId(null)
      setClusterId(null)
      setLevel("fields")
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setNaming(false)
    }
  }

  const activeField = atlas?.fields.find((field) => field.id === fieldId) ?? null
  const activeCluster = activeField?.clusters.find((cluster) => cluster.id === clusterId) ?? null
  const mapReady = Boolean(atlas && atlas.fields.length > 0)

  const nodeById = useMemo(() => new Map((graph?.nodes ?? []).map((n) => [n.id, n])), [graph])
  const visibleTypes = (type: string) => !hiddenTypes.has(type)

  const { nodes, edges } = useMemo(() => {
    const nodes: FactGraphNode[] = []
    const edges: FactGraphEdge[] = []
    if (!graph) return { nodes, edges }
    for (const node of graph.nodes) {
      if (!visibleTypes(node.entityType)) continue
      nodes.push({
        id: `n:${node.id}`,
        label: node.name,
        type: node.entityType,
        focus: node.focus,
        size: Math.min(16, 6 + Math.log2(1 + node.mentions) * 2),
      })
    }
    const shown = new Set(nodes.map((n) => n.id))
    for (const edge of graph.edges) {
      const source = `n:${edge.source}`
      if (!shown.has(source)) continue
      let target: string
      if (edge.target != null) {
        target = `n:${edge.target}`
        if (!shown.has(target)) continue
      } else {
        if (!visibleTypes("value")) continue
        target = `v:${edge.id}`
        const label = (edge.value ?? "").length > 40 ? `${(edge.value ?? "").slice(0, 38)}…` : edge.value ?? ""
        nodes.push({ id: target, label, type: "value" })
      }
      edges.push({
        id: `f:${edge.id}`,
        source,
        target,
        label: edge.invalidAt ? `${edge.predicate} (until ${edge.invalidAt.slice(0, 10)})` : edge.predicate,
        historical: Boolean(edge.invalidAt),
      })
    }
    return { nodes, edges }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [graph, hiddenTypes])

  const selectedEdge = selection?.kind === "edge" ? graph?.edges.find((e) => e.id === selection.id) : undefined
  const selectedNode = selection?.kind === "node" ? nodeById.get(selection.id) : undefined
  const nodeFacts = selectedNode ? (graph?.edges ?? []).filter((e) => e.source === selectedNode.id || e.target === selectedNode.id) : []
  const types = [...new Set((graph?.nodes ?? []).map((n) => n.entityType)), "value"]

  const openEvidence = (evidence: EvidenceRef) => {
    if (!project) return
    const rel = evidence.mediaPath ?? evidence.sourcePath
    openPathInPreview(`${project.path.replace(/\/+$/, "")}/${rel}`)
  }

  const evidenceList = (edge: NeighborhoodEdge) => (
    <div className="space-y-1.5">
      {edge.evidence.map((evidence, i) => (
        <div key={`${edge.id}-${i}`} className="flex items-start gap-2 text-xs">
          {evidence.mediaPath && project && (
            <img
              src={convertFileSrc(`${project.path.replace(/\/+$/, "")}/${evidence.mediaPath}`)}
              alt={evidence.quote}
              className="h-14 w-14 shrink-0 rounded border object-cover"
            />
          )}
          <div className="min-w-0">
            {evidence.quote && <div className="italic text-muted-foreground">“{evidence.quote}”</div>}
            {evidence.retired && <div className="text-[10px] uppercase text-amber-600">{t("graph.evidenceRetired")}</div>}
            <button type="button" className="text-primary hover:underline" onClick={() => openEvidence(evidence)}>
              {fileName(evidence.sourcePath)}
              {evidence.page != null ? ` · p. ${evidence.page}` : ""}
            </button>
          </div>
        </div>
      ))}
    </div>
  )

  return (
    <div className="flex h-full min-h-0">
      <div className="flex min-w-0 flex-1 flex-col gap-2 p-3">
        {mapReady && (
          <div className="flex flex-wrap items-center gap-1.5 text-xs">
            {(["fields", "clusters", "categories", "entities"] as MapLevel[]).map((item) => (
              <button
                key={item}
                type="button"
                className={`rounded-full border px-2.5 py-1 ${level === item ? "border-primary bg-primary/10 font-medium" : "text-muted-foreground"}`}
                onClick={() => setLevel(item)}
              >
                {t(item === "fields" ? "graph.mapFields" : item === "clusters" ? "graph.mapClusters" : item === "categories" ? "graph.mapCategories" : "graph.mapEntities")}
              </button>
            ))}
            <button type="button" className="ml-auto rounded border px-2 py-1 disabled:opacity-50" disabled={naming} onClick={() => void nameMap()}>
              {naming ? t("graph.mapNaming") : t("graph.mapName")}
            </button>
          </div>
        )}
        {mapReady && level !== "entities" && (
          <div className="text-[11px] text-muted-foreground">
            <button type="button" className="hover:underline" onClick={() => { setFieldId(null); setClusterId(null); setLevel("fields") }}>{t("graph.mapFields")}</button>
            {activeField && (
              <>
                {" / "}
                <button type="button" className="hover:underline" onClick={() => { setClusterId(null); setLevel("clusters") }}>{activeField.name}</button>
              </>
            )}
            {activeCluster && <>{" / "}{activeCluster.name}</>}
            {atlas && !atlas.named && <span className="ml-2">{t("graph.mapProvisional")}</span>}
          </div>
        )}
        {error && <div className="rounded border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive">{error}</div>}
        {level !== "entities" && atlas ? (
          <div className="min-h-0 flex-1 overflow-auto">
            <div className="grid grid-cols-[repeat(auto-fill,minmax(190px,1fr))] gap-2">
              {level === "fields" && atlas.fields.map((field) => (
                <button
                  key={field.id}
                  type="button"
                  className="rounded-lg border p-3 text-left hover:bg-accent"
                  onClick={() => { setFieldId(field.id); setClusterId(null); setLevel("clusters") }}
                >
                  <div className="font-medium">{field.name}</div>
                  <div className="mt-1 line-clamp-3 text-[11px] text-muted-foreground">{field.summary}</div>
                  <div className="mt-2 text-[11px] text-muted-foreground">{field.clusters.length}</div>
                </button>
              ))}
              {level === "clusters" && (activeField ? [{ field: activeField, clusters: activeField.clusters }] : atlas.fields.map((field) => ({ field, clusters: field.clusters }))).flatMap(({ field, clusters }) =>
                clusters.map((cluster) => (
                  <button
                    key={cluster.id}
                    type="button"
                    className="rounded-lg border p-3 text-left hover:bg-accent"
                    onClick={() => { setFieldId(field.id); setClusterId(cluster.id); setLevel("categories") }}
                  >
                    <div className="text-[11px] text-muted-foreground">{field.name}</div>
                    <div className="font-medium">{cluster.name}</div>
                    <div className="mt-1 line-clamp-3 text-[11px] text-muted-foreground">{cluster.summary}</div>
                    <div className="mt-2 text-[11px] text-muted-foreground">{cluster.categories.length}</div>
                  </button>
                )),
              )}
              {level === "categories" && (activeCluster
                ? activeCluster.categories
                : (activeField ? activeField.clusters : atlas.fields.flatMap((field) => field.clusters)).flatMap((cluster) => cluster.categories)
              ).map((category) => (
                <button
                  key={category.name}
                  type="button"
                  className="rounded-lg border p-3 text-left hover:bg-accent"
                  onClick={() => {
                    const example = category.examples[0]
                    if (!example) return
                    setLevel("entities")
                    void load({ entityId: example.id })
                  }}
                >
                  <div className="font-medium">{category.name}</div>
                  <div className="mt-1 text-[11px] text-muted-foreground">{category.count}</div>
                  <div className="mt-2 text-[11px]">{category.examples.map((example) => example.name).join(" · ")}</div>
                </button>
              ))}
            </div>
          </div>
        ) : (
        <>
        <form
          className="flex items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault()
            setLevel("entities")
            void load({ query: query.trim() })
          }}
        >
          <div className="relative flex-1">
            <Search className="absolute left-2 top-2.5 h-3.5 w-3.5 text-muted-foreground" />
            <Input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder={t("graph.evidenceSearchPlaceholder")}
              className="pl-7"
            />
          </div>
          <Button type="submit" size="sm" disabled={loading}>{t("graph.evidenceSearch")}</Button>
          <Button type="button" size="sm" variant="outline" disabled={loading} onClick={() => { setQuery(""); void load({}) }}>
            <Maximize2 className="mr-1 h-3.5 w-3.5" />
            {t("graph.evidenceOverview")}
          </Button>
        </form>
        <div className="flex flex-wrap items-center gap-2 text-[11px]">
          {types.map((type) => (
            <label key={type} className="inline-flex items-center gap-1">
              <input
                type="checkbox"
                checked={!hiddenTypes.has(type)}
                onChange={(e) =>
                  setHiddenTypes((prev) => {
                    const next = new Set(prev)
                    if (e.target.checked) next.delete(type)
                    else next.add(type)
                    return next
                  })
                }
              />
              {type}
            </label>
          ))}
          <label className="inline-flex items-center gap-1 font-medium">
            <input
              type="checkbox"
              checked={showHistory}
              onChange={(e) => {
                setShowHistory(e.target.checked)
                void load(lastArgs, e.target.checked)
              }}
            />
            {t("graph.evidenceHistory")}
          </label>
          <span className="ml-auto text-muted-foreground">
            {t("graph.evidenceCounts", { entities: graph?.nodes.length ?? 0, facts: graph?.edges.length ?? 0 })}
          </span>
        </div>
        {graph && graph.nodes.length === 0 && !loading ? (
          <div className="flex flex-1 items-center justify-center text-sm text-muted-foreground">{t("graph.evidenceEmpty")}</div>
        ) : (
          <FactGraphCanvas
            className="min-h-0 flex-1"
            nodes={nodes}
            edges={edges}
            selectedEdge={selection?.kind === "edge" ? `f:${selection.id}` : null}
            onSelectEdge={(id) => setSelection({ kind: "edge", id: Number(id.slice(2)) })}
            onSelectNode={(id) => {
              if (id.startsWith("n:")) setSelection({ kind: "node", id: Number(id.slice(2)) })
            }}
          />
        )}
        <EntityTypeLegend types={nodes.map((n) => n.type)} />
        </>
        )}
      </div>
      <div className="w-[340px] shrink-0 overflow-auto border-l p-3 text-sm">
        {level !== "entities" ? (
          <div className="space-y-2 text-xs text-muted-foreground">
            <p>{t("graph.mapHint")}</p>
            {activeField && <p className="text-foreground">{activeField.summary}</p>}
            {activeCluster && <p>{activeCluster.summary}</p>}
          </div>
        ) : selectedEdge ? (
          <div className="space-y-2">
            <div className="text-xs text-muted-foreground">
              {nodeById.get(selectedEdge.source)?.name} → {selectedEdge.predicate.replace(/_/g, " ")} →{" "}
              {selectedEdge.target != null ? nodeById.get(selectedEdge.target)?.name : selectedEdge.value}
            </div>
            <div className="font-medium">{selectedEdge.statement}</div>
            {selectedEdge.date && <div className="text-xs text-muted-foreground">{selectedEdge.date}</div>}
            <div className="text-[11px] text-muted-foreground">
              {t("graph.evidenceRecorded", { at: selectedEdge.recordedFrom ?? "—" })}
              {selectedEdge.invalidAt && ` · ${t("graph.evidenceReplaced", { at: selectedEdge.invalidAt })}`}
            </div>
            {evidenceList(selectedEdge)}
          </div>
        ) : selectedNode ? (
          <div className="space-y-2">
            <div>
              <div className="font-semibold">{selectedNode.name}</div>
              <div className="text-xs text-muted-foreground">
                {selectedNode.entityType} · {t("graph.evidenceMentions", { count: selectedNode.mentions })}
              </div>
            </div>
            {selectedNode.description && <p className="text-xs">{selectedNode.description}</p>}
            <Button size="sm" variant="outline" onClick={() => void load({ entityId: selectedNode.id })}>
              {t("graph.evidenceExpand")}
            </Button>
            <div className="space-y-2">
              {nodeFacts.slice(0, 40).map((edge) => (
                <button
                  key={edge.id}
                  type="button"
                  className="block w-full rounded px-1.5 py-1 text-left text-xs hover:bg-accent"
                  onClick={() => setSelection({ kind: "edge", id: edge.id })}
                >
                  {edge.statement}
                  {edge.evidence[0]?.page != null && <span className="text-muted-foreground"> · p. {edge.evidence[0].page}</span>}
                </button>
              ))}
            </div>
          </div>
        ) : (
          <p className="text-xs text-muted-foreground">{t("graph.evidenceSelectHint")}</p>
        )}
      </div>
    </div>
  )
}
