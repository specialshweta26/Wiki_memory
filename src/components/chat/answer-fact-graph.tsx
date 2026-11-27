import { useMemo, useState } from "react"
import { useTranslation } from "react-i18next"
import { convertFileSrc } from "@tauri-apps/api/core"
import { useWikiStore } from "@/stores/wiki-store"
import type { MessageReference, ReferenceFact } from "@/stores/chat-store"
import {
  EntityTypeLegend,
  FactGraphCanvas,
  type FactGraphEdge,
  type FactGraphNode,
} from "@/components/graph/fact-graph-canvas"

const MAX_FACTS = 30

export interface FactGraphData {
  facts: ReferenceFact[]
  nodes: FactGraphNode[]
  edges: FactGraphEdge[]
}

const entityId = (name: string) => `e:${name.trim().toLowerCase()}`

/** Build graph data from the structured facts attached to references. */
export function buildFactGraph(references: MessageReference[]): FactGraphData {
  const facts: ReferenceFact[] = []
  const seen = new Set<string>()
  const focus = new Set<string>()
  for (const reference of references) {
    for (const name of reference.factEntities ?? []) focus.add(entityId(name))
    for (const fact of reference.facts ?? []) {
      const key = fact.statement.trim().toLowerCase()
      if (seen.has(key) || facts.length >= MAX_FACTS) continue
      seen.add(key)
      facts.push(fact)
    }
  }
  const nodes = new Map<string, FactGraphNode>()
  const edges: FactGraphEdge[] = []
  facts.forEach((fact, index) => {
    const source = entityId(fact.subject)
    if (!nodes.has(source)) {
      nodes.set(source, { id: source, label: fact.subject, type: fact.subjectType || "other", focus: focus.has(source) })
    }
    const isValue = !fact.objectType
    const target = isValue ? `v:${index}` : entityId(fact.object)
    if (!nodes.has(target)) {
      const label = isValue && fact.object.length > 40 ? `${fact.object.slice(0, 38)}…` : fact.object
      nodes.set(target, { id: target, label, type: isValue ? "value" : fact.objectType || "other", focus: focus.has(target) })
    }
    edges.push({ id: `f:${index}`, source, target, label: fact.predicate })
  })
  return { facts, nodes: [...nodes.values()], edges }
}

function fileName(path: string): string {
  return path.split("/").pop() ?? path
}

export function AnswerFactGraph({
  references,
  onOpenEvidence,
  canvasClassName,
}: {
  references: MessageReference[]
  onOpenEvidence?: (reference: MessageReference) => void
  canvasClassName?: string
}) {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const data = useMemo(() => buildFactGraph(references), [references])
  const [selected, setSelected] = useState<string | null>("f:0")
  if (data.facts.length === 0) return null

  const index = selected?.startsWith("f:") ? Number(selected.slice(2)) : 0
  const fact = data.facts[index] ?? data.facts[0]
  const selectNode = (nodeId: string) => {
    const edge = data.edges.find((e) => e.source === nodeId || e.target === nodeId)
    if (edge) setSelected(edge.id)
  }

  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between gap-2">
        <span className="text-[11px] font-medium">{t("chat.factGraphTitle", { count: data.facts.length })}</span>
        <EntityTypeLegend types={data.nodes.map((n) => n.type)} />
      </div>
      <FactGraphCanvas
        nodes={data.nodes}
        edges={data.edges}
        selectedEdge={selected}
        onSelectEdge={setSelected}
        onSelectNode={selectNode}
        className={canvasClassName}
      />
      {fact && (
        <div className="rounded-md bg-muted/40 px-2 py-1.5 text-xs">
          <div className="font-medium">
            {fact.statement}
            {fact.date && !fact.statement.includes(fact.date) && <span className="text-muted-foreground"> ({fact.date})</span>}
          </div>
          <div className="mt-1 space-y-1">
            {fact.evidence.map((evidence, i) => {
              const label = `${fileName(evidence.sourcePath)}${evidence.page != null ? ` · p. ${evidence.page}` : ""}`
              return (
                <div key={`${evidence.sourcePath}-${evidence.chunkIndex}-${i}`} className="flex items-start gap-2">
                  {evidence.mediaPath && projectPath && (
                    <img
                      src={convertFileSrc(`${projectPath.replace(/\/+$/, "")}/${evidence.mediaPath}`)}
                      alt={evidence.quote || label}
                      className="h-12 w-12 shrink-0 rounded border object-cover"
                    />
                  )}
                  <div className="min-w-0">
                    {evidence.quote && <div className="italic text-muted-foreground">“{evidence.quote}”</div>}
                    <button
                      type="button"
                      className="text-[11px] text-primary hover:underline"
                      onClick={() =>
                        onOpenEvidence?.({
                          title: label,
                          path: evidence.mediaPath ?? evidence.sourcePath,
                          kind: "external",
                          source: "Source",
                          snippet: evidence.quote || fact.statement,
                        })
                      }
                    >
                      {label}
                    </button>
                  </div>
                </div>
              )
            })}
          </div>
          <div className="mt-1 text-[10px] text-muted-foreground">{t("chat.factGraphHint")}</div>
        </div>
      )}
    </div>
  )
}

/** Thumbnails of figures the answer drew on, with source and page. */
export function AnswerFigures({
  references,
  onOpenFigure,
  large = false,
}: {
  references: MessageReference[]
  onOpenFigure?: (reference: MessageReference) => void
  large?: boolean
}) {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const figures = references.filter((reference) => reference.source === "Image").slice(0, 8)
  if (figures.length === 0 || !projectPath) return null
  const root = projectPath.replace(/\/+$/, "")
  return (
    <div>
      <div className="mb-1 text-[11px] font-medium">{t("chat.figuresTitle", { count: figures.length })}</div>
      <div className={large ? "grid grid-cols-2 gap-3" : "flex gap-2 overflow-x-auto"}>
        {figures.map((figure) => (
          <button
            key={figure.path}
            type="button"
            onClick={() => onOpenFigure?.(figure)}
            className={large ? "text-left" : "w-32 shrink-0 text-left"}
            title={figure.snippet ?? figure.title}
          >
            <img
              src={convertFileSrc(`${root}/${figure.path}`)}
              alt={figure.title}
              className={large ? "h-40 w-full rounded border object-contain bg-muted/30" : "h-24 w-32 rounded border object-cover"}
            />
            <div className="mt-0.5 line-clamp-2 text-[10px] text-muted-foreground">{figure.title}</div>
          </button>
        ))}
      </div>
    </div>
  )
}
