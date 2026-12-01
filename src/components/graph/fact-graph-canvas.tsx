import { useEffect, useMemo, useState } from "react"
import Graph, { MultiDirectedGraph } from "graphology"
import forceAtlas2 from "graphology-layout-forceatlas2"
import { SigmaContainer, useLoadGraph, useRegisterEvents, useSigma } from "@react-sigma/core"
import "@react-sigma/core/lib/style.css"

/**
 * Directed, labelled entity–relation graph for knowledge-graph facts.
 * Shared by the chat answer graph and the Graph view's evidence mode.
 */

export interface FactGraphNode {
  id: string
  label: string
  /** Entity type (person, organization, place…) or "value" for literals. */
  type: string
  focus?: boolean
  size?: number
}

export interface FactGraphEdge {
  id: string
  source: string
  target: string
  label: string
  /** Fact replaced by a later revision (drawn faded). */
  historical?: boolean
}

export const ENTITY_TYPE_COLORS: Record<string, string> = {
  person: "#60a5fa",
  organization: "#a78bfa",
  place: "#34d399",
  event: "#f59e0b",
  product: "#f472b6",
  project: "#fb923c",
  concept: "#2dd4bf",
  document: "#94a3b8",
  role: "#facc15",
  other: "#cbd5e1",
  value: "#e5e7eb",
}

export function entityColor(type: string | null | undefined): string {
  return ENTITY_TYPE_COLORS[type ?? "other"] ?? ENTITY_TYPE_COLORS.other
}

function useDarkMode(): boolean {
  const [dark, setDark] = useState(() => document.documentElement.classList.contains("dark"))
  useEffect(() => {
    const root = document.documentElement
    const observer = new MutationObserver(() => setDark(root.classList.contains("dark")))
    observer.observe(root, { attributes: true, attributeFilter: ["class"] })
    return () => observer.disconnect()
  }, [])
  return dark
}

function Loader({ nodes, edges, selectedEdge }: { nodes: FactGraphNode[]; edges: FactGraphEdge[]; selectedEdge?: string | null }) {
  const loadGraph = useLoadGraph()
  useEffect(() => {
    const graph = new Graph({ type: "directed", multi: true })
    const count = Math.max(nodes.length, 1)
    nodes.forEach((node, index) => {
      const angle = (index / count) * Math.PI * 2
      graph.addNode(node.id, {
        x: Math.cos(angle) * (node.focus ? 0.3 : 1),
        y: Math.sin(angle) * (node.focus ? 0.3 : 1),
        size: node.size ?? (node.focus ? 12 : node.type === "value" ? 5 : 8),
        color: entityColor(node.type),
        label: node.label,
        forceLabel: node.focus || nodes.length <= 25,
      })
    })
    edges.forEach((edge) => {
      if (!graph.hasNode(edge.source) || !graph.hasNode(edge.target)) return
      const selected = edge.id === selectedEdge
      graph.addDirectedEdgeWithKey(edge.id, edge.source, edge.target, {
        label: edge.label.replace(/_/g, " "),
        size: selected ? 3 : 1.5,
        color: selected ? "#f97316" : edge.historical ? "rgba(148,163,184,0.35)" : "rgba(100,116,139,0.6)",
        forceLabel: selected || edges.length <= 20,
      })
    })
    if (graph.order > 1) {
      forceAtlas2.assign(graph, {
        iterations: Math.min(300, 60 + graph.order * 4),
        settings: { ...forceAtlas2.inferSettings(graph), gravity: 1.5, scalingRatio: 6 },
      })
    }
    loadGraph(graph)
  }, [nodes, edges, selectedEdge, loadGraph])
  return null
}

function Events({ onSelectNode, onSelectEdge }: { onSelectNode?: (id: string) => void; onSelectEdge?: (id: string) => void }) {
  const registerEvents = useRegisterEvents()
  const sigma = useSigma()
  useEffect(() => {
    const pointer = () => { sigma.getContainer().style.cursor = "pointer" }
    const normal = () => { sigma.getContainer().style.cursor = "default" }
    return registerEvents({
      enterNode: pointer,
      leaveNode: normal,
      enterEdge: pointer,
      leaveEdge: normal,
      clickNode: ({ node }) => onSelectNode?.(node),
      clickEdge: ({ edge }) => onSelectEdge?.(edge),
    })
  }, [onSelectEdge, onSelectNode, registerEvents, sigma])
  return null
}

export function FactGraphCanvas({
  nodes,
  edges,
  selectedEdge,
  onSelectNode,
  onSelectEdge,
  className = "h-56",
}: {
  nodes: FactGraphNode[]
  edges: FactGraphEdge[]
  selectedEdge?: string | null
  onSelectNode?: (id: string) => void
  onSelectEdge?: (id: string) => void
  className?: string
}) {
  const dark = useDarkMode()
  const settings = useMemo(
    () => ({
      defaultNodeType: "circle",
      defaultEdgeType: "arrow",
      renderEdgeLabels: true,
      enableEdgeEvents: true,
      hideEdgesOnMove: false,
      hideLabelsOnMove: false,
      labelColor: { color: dark ? "#f8fafc" : "#1e293b" },
      edgeLabelColor: { color: dark ? "#cbd5e1" : "#475569" },
      labelSize: 11,
      edgeLabelSize: 10,
      labelWeight: "600",
      stagePadding: 28,
      allowInvalidContainer: true,
    }),
    [dark],
  )
  return (
    <div className={`${className} overflow-hidden rounded-md border border-border/50`}>
      {/* Two facts can link the same pair of entities, so the container's own
          graph must allow several edges between two nodes, like the loaded one. */}
      <SigmaContainer key={dark ? "dark" : "light"} graph={MultiDirectedGraph} style={{ width: "100%", height: "100%", background: "transparent" }} settings={settings}>
        <Loader nodes={nodes} edges={edges} selectedEdge={selectedEdge} />
        <Events onSelectNode={onSelectNode} onSelectEdge={onSelectEdge} />
      </SigmaContainer>
    </div>
  )
}

export function EntityTypeLegend({ types }: { types: string[] }) {
  const unique = [...new Set(types)].filter(Boolean)
  if (unique.length === 0) return null
  return (
    <div className="flex flex-wrap gap-x-3 gap-y-1 text-[10px] text-muted-foreground">
      {unique.map((type) => (
        <span key={type} className="inline-flex items-center gap-1">
          <span className="inline-block h-2 w-2 rounded-full" style={{ background: entityColor(type) }} />
          {type}
        </span>
      ))}
    </div>
  )
}
