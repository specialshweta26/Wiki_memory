import { useCallback, useEffect, useMemo, useState } from "react"
import { useTranslation } from "react-i18next"
import { MessageSquare, RefreshCw, Search, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { EntityTypeLegend, FactGraphCanvas, type FactGraphEdge, type FactGraphNode } from "@/components/graph/fact-graph-canvas"
import { conversationGraph, type ConversationGraph } from "@/lib/memory"

type Selection = { kind: "node"; id: number } | { kind: "fact"; id: number } | null

/**
 * What the knowledge graph learned from the person's conversations: the
 * people and things their memories are about, and the facts taken from
 * their chats, each linked back to the chat it came from.
 */
export function MemoryGraph({
  projectPath,
  chatExists,
  onOpenChat,
}: {
  projectPath: string
  chatExists: (sessionId: string) => boolean
  onOpenChat: (sessionId: string) => void
}) {
  const { t } = useTranslation()
  const [graph, setGraph] = useState<ConversationGraph | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [query, setQuery] = useState("")
  const [selection, setSelection] = useState<Selection>(null)

  const load = useCallback(async () => {
    setLoading(true)
    try {
      setGraph(await conversationGraph(projectPath))
      setError(null)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setLoading(false)
    }
  }, [projectPath])

  useEffect(() => {
    void load()
  }, [load])

  const needle = query.trim().toLowerCase()
  const { nodes, edges } = useMemo(() => {
    if (!graph) return { nodes: [] as FactGraphNode[], edges: [] as FactGraphEdge[] }
    const nodes: FactGraphNode[] = graph.nodes.map((n) => ({
      id: `n:${n.id}`,
      label: n.name,
      type: n.entityType || "other",
      focus: needle !== "" && n.name.toLowerCase().includes(needle),
      size: 5 + Math.min(10, Math.sqrt(n.memories + n.facts) * 2.5),
    }))
    const edges: FactGraphEdge[] = []
    for (const f of graph.facts) {
      if (f.target != null) {
        edges.push({ id: `f:${f.id}`, source: `n:${f.source}`, target: `n:${f.target}`, label: f.predicate })
      } else if (f.value) {
        nodes.push({ id: `v:${f.id}`, label: f.value, type: "value", size: 4 })
        edges.push({ id: `f:${f.id}`, source: `n:${f.source}`, target: `v:${f.id}`, label: f.predicate })
      }
    }
    return { nodes, edges }
  }, [graph, needle])

  const entity = selection?.kind === "node" ? graph?.nodes.find((n) => n.id === selection.id) : undefined
  const fact = selection?.kind === "fact" ? graph?.facts.find((f) => f.id === selection.id) : undefined
  const names = useMemo(() => new Map((graph?.nodes ?? []).map((n) => [n.id, n.name])), [graph])
  const entityFacts = entity ? (graph?.facts ?? []).filter((f) => f.source === entity.id || f.target === entity.id) : []
  const entityMemories = entity ? (graph?.memories ?? []).filter((m) => m.entityIds.includes(entity.id)) : []

  const chatButton = (sessionId: string) =>
    sessionId && chatExists(sessionId) ? (
      <Button key={sessionId} size="sm" variant="outline" className="h-6 text-[10px]" onClick={() => onOpenChat(sessionId)}>
        <MessageSquare className="mr-1 h-3 w-3" />
        {t("memory.openChat")}
      </Button>
    ) : null

  const factRow = (f: ConversationGraph["facts"][number]) => (
    <li key={f.id} className="space-y-1 py-2">
      <div className="leading-snug">{f.statement}</div>
      <div className="flex flex-wrap items-center gap-2 text-[10px] text-muted-foreground">
        <span className="rounded bg-muted px-1.5 py-0.5">
          {names.get(f.source) ?? "?"} → {f.predicate} → {f.target != null ? names.get(f.target) ?? "?" : f.value}
        </span>
        {f.date && <span>{f.date}</span>}
        {f.sessionIds.map(chatButton)}
      </div>
      {f.quote && <div className="border-l-2 pl-2 text-[11px] italic text-muted-foreground">“{f.quote}”</div>}
    </li>
  )

  return (
    <div className="flex min-h-0 flex-1">
      <div className="flex min-w-0 flex-1 flex-col gap-2 p-3">
        <div className="flex flex-wrap items-center gap-2">
          <div className="relative max-w-xs flex-1">
            <Search className="absolute left-2 top-2 h-3.5 w-3.5 text-muted-foreground" />
            <Input className="h-8 pl-7 text-xs" value={query} onChange={(e) => setQuery(e.target.value)} placeholder={t("memory.graphSearch")} />
          </div>
          <Button variant="ghost" size="sm" className="h-7 text-xs" onClick={() => void load()} disabled={loading}>
            <RefreshCw className={`mr-1 h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            {t("memory.refresh")}
          </Button>
          {graph && (
            <span className="text-[11px] text-muted-foreground">
              {t("memory.graphCounts", { entities: graph.nodes.length, facts: graph.facts.length, memories: graph.memories.length })}
            </span>
          )}
        </div>
        <p className="text-[11px] text-muted-foreground">{t("memory.graphHint")}</p>
        {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}
        {graph?.truncated && <p className="text-[11px] text-muted-foreground">{t("memory.graphTruncated", { count: graph.nodes.length })}</p>}
        {graph && graph.nodes.length === 0 ? (
          <p className="py-8 text-center text-xs text-muted-foreground">{t("memory.graphEmpty")}</p>
        ) : (
          <>
            <FactGraphCanvas
              className="min-h-[320px] flex-1"
              nodes={nodes}
              edges={edges}
              selectedEdge={fact ? `f:${fact.id}` : null}
              onSelectNode={(id) => {
                if (id.startsWith("n:")) setSelection({ kind: "node", id: Number(id.slice(2)) })
                else if (id.startsWith("v:")) setSelection({ kind: "fact", id: Number(id.slice(2)) })
              }}
              onSelectEdge={(id) => setSelection({ kind: "fact", id: Number(id.slice(2)) })}
            />
            <EntityTypeLegend types={nodes.map((n) => n.type)} />
          </>
        )}
      </div>

      {(entity || fact) && (
        <aside className="w-80 shrink-0 overflow-y-auto border-l px-3 py-3 text-xs">
          <div className="mb-2 flex items-start justify-between gap-2">
            <div>
              <div className="text-sm font-semibold">{entity ? entity.name : fact?.predicate}</div>
              {entity && <div className="text-[10px] text-muted-foreground">{entity.entityType}</div>}
            </div>
            <Button size="sm" variant="ghost" className="h-6 w-6 p-0" aria-label={t("memory.graphClose")} onClick={() => setSelection(null)}>
              <X className="h-3.5 w-3.5" />
            </Button>
          </div>
          {entity?.description && <p className="mb-2 text-muted-foreground">{entity.description}</p>}
          {fact && <ul>{factRow(fact)}</ul>}
          {entity && (
            <>
              <h3 className="mt-2 font-medium">{t("memory.graphFacts", { count: entityFacts.length })}</h3>
              {entityFacts.length === 0 ? (
                <p className="py-1 text-muted-foreground">{t("memory.graphNoFacts")}</p>
              ) : (
                <ul className="divide-y">{entityFacts.map(factRow)}</ul>
              )}
              <h3 className="mt-3 font-medium">{t("memory.graphMemories", { count: entityMemories.length })}</h3>
              {entityMemories.length === 0 ? (
                <p className="py-1 text-muted-foreground">{t("memory.graphNoMemories")}</p>
              ) : (
                <ul className="divide-y">
                  {entityMemories.map((m) => (
                    <li key={m.id} className="space-y-1 py-2">
                      <div className="leading-snug">{m.content}</div>
                      <div className="flex flex-wrap items-center gap-2 text-[10px] text-muted-foreground">
                        <span className="rounded bg-muted px-1.5 py-0.5">{t(`memory.kinds.${m.kind}`, { defaultValue: m.kind })}</span>
                        {chatButton(m.sessionId)}
                      </div>
                    </li>
                  ))}
                </ul>
              )}
            </>
          )}
        </aside>
      )}
    </div>
  )
}
