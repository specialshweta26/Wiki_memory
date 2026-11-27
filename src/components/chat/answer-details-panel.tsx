import { useCallback, useMemo, useRef, useState } from "react"
import { useTranslation } from "react-i18next"
import { FileText, Image as ImageIcon, Network, X, ExternalLink, ChevronDown, ChevronRight } from "lucide-react"
import { useAnswerDetailsStore, type AnswerDetailsTab } from "@/stores/answer-details-store"
import type { MessageReference } from "@/stores/chat-store"
import { AnswerFactGraph, AnswerFigures, buildFactGraph } from "@/components/chat/answer-fact-graph"
import { ReferenceKnowledgeGraph } from "@/components/chat/reference-knowledge-graph"

const MIN_WIDTH = 320
const MAX_WIDTH = 900

function fileName(path: string): string {
  return path.split("/").pop() ?? path
}

function sourceLabel(reference: MessageReference): string {
  return reference.source ?? (reference.kind === "wiki" ? "Wiki" : "Source")
}

/** One source in the Sources tab: title, kind, and its excerpt or facts. */
function SourceItem({
  reference,
  index,
  onOpen,
}: {
  reference: MessageReference
  index: number
  onOpen?: (reference: MessageReference) => void
}) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(false)
  const facts = reference.facts ?? []
  const hasBody = facts.length > 0 || Boolean(reference.snippet)
  return (
    <div className="border-b px-3 py-2 text-xs">
      <div className="flex items-start gap-2">
        <span className="mt-0.5 w-5 shrink-0 text-right text-[10px] text-muted-foreground">[{index + 1}]</span>
        <button
          type="button"
          className="flex min-w-0 flex-1 items-start gap-1 text-left"
          onClick={() => hasBody && setOpen(!open)}
        >
          {hasBody && (open ? <ChevronDown className="mt-0.5 h-3 w-3 shrink-0" /> : <ChevronRight className="mt-0.5 h-3 w-3 shrink-0" />)}
          <span className="min-w-0">
            <span className="block font-medium leading-snug">
              {facts.length > 0 ? t("chat.factsSource", { count: facts.length }) : reference.title}
            </span>
            {facts.length === 0 && <span className="block truncate text-[10px] text-muted-foreground">{reference.path}</span>}
          </span>
        </button>
        <span className="shrink-0 rounded border px-1 text-[10px] text-muted-foreground">{sourceLabel(reference)}</span>
        {onOpen && facts.length === 0 && (
          <button
            type="button"
            onClick={() => onOpen(reference)}
            className="shrink-0 rounded p-0.5 text-muted-foreground hover:bg-accent hover:text-foreground"
            title={t("chat.openSource")}
          >
            <ExternalLink className="h-3 w-3" />
          </button>
        )}
      </div>
      {open && facts.length > 0 && (
        <ul className="mt-1.5 space-y-1 pl-7">
          {facts.map((fact, i) => (
            <li key={i} className="leading-snug">
              {fact.statement}
              {fact.date && !fact.statement.includes(fact.date) && <span className="text-muted-foreground"> ({fact.date})</span>}
              {fact.evidence[0] && (
                <span className="ml-1 text-[10px] text-muted-foreground">
                  — {fileName(fact.evidence[0].sourcePath)}
                  {fact.evidence[0].page != null ? `, p. ${fact.evidence[0].page}` : ""}
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
      {open && facts.length === 0 && reference.snippet && (
        <div className="mt-1.5 max-h-72 overflow-auto whitespace-pre-wrap rounded bg-muted/40 p-2 pl-3 text-[11px] leading-relaxed text-foreground/85">
          {reference.snippet}
        </div>
      )}
    </div>
  )
}

/**
 * Side pane for one answer: evidence graph, sources and figures, so the
 * answer itself stays plain text in the conversation.
 */
export function AnswerDetailsPanel({ width, onResize }: { width: number; onResize: (width: number) => void }) {
  const { t } = useTranslation()
  const details = useAnswerDetailsStore((s) => s.details)
  const setTab = useAnswerDetailsStore((s) => s.setTab)
  const close = useAnswerDetailsStore((s) => s.close)
  const dragStart = useRef<{ x: number; width: number } | null>(null)
  const references = details?.references ?? []
  const factCount = useMemo(() => buildFactGraph(references).facts.length, [references])
  const figures = references.filter((r) => r.source === "Image")
  const sources = references.filter((r) => r.source !== "Image")
  const hasWikiGraph = references.some((r) => r.source === "Graph" && (r.graphRelations?.length ?? 0) > 0)

  const startResize = useCallback((event: React.PointerEvent<HTMLDivElement>) => {
    event.preventDefault()
    dragStart.current = { x: event.clientX, width }
    event.currentTarget.setPointerCapture(event.pointerId)
  }, [width])
  const resize = useCallback((event: React.PointerEvent<HTMLDivElement>) => {
    if (!dragStart.current) return
    const next = dragStart.current.width + dragStart.current.x - event.clientX
    onResize(Math.max(MIN_WIDTH, Math.min(MAX_WIDTH, next)))
  }, [onResize])
  const stopResize = useCallback((event: React.PointerEvent<HTMLDivElement>) => {
    dragStart.current = null
    if (event.currentTarget.hasPointerCapture(event.pointerId)) event.currentTarget.releasePointerCapture(event.pointerId)
  }, [])

  if (!details) return null
  const tabs: Array<{ id: AnswerDetailsTab; label: string; icon: typeof FileText; count: number }> = [
    { id: "graph", label: t("chat.tabGraph"), icon: Network, count: factCount },
    { id: "sources", label: t("chat.tabSources"), icon: FileText, count: sources.length },
    { id: "figures", label: t("chat.tabFigures"), icon: ImageIcon, count: figures.length },
  ]

  return (
    <aside className="relative flex h-full min-w-[320px] max-w-[60%] shrink-0 flex-col border-l bg-background" style={{ width }}>
      <div
        role="separator"
        aria-orientation="vertical"
        className="absolute -left-1 top-0 z-10 h-full w-2 cursor-col-resize hover:bg-primary/15"
        onPointerDown={startResize}
        onPointerMove={resize}
        onPointerUp={stopResize}
        onPointerCancel={stopResize}
      />
      <div className="flex items-center gap-1 border-b px-2 py-1.5">
        {tabs.map((tab) => (
          <button
            key={tab.id}
            type="button"
            disabled={tab.count === 0 && !(tab.id === "graph" && hasWikiGraph)}
            onClick={() => setTab(tab.id)}
            className={`inline-flex items-center gap-1 rounded-md px-2 py-1 text-xs disabled:opacity-40 ${
              details.tab === tab.id ? "bg-primary text-primary-foreground" : "text-muted-foreground hover:bg-accent"
            }`}
          >
            <tab.icon className="h-3.5 w-3.5" />
            {tab.label}
            <span className="opacity-70">{tab.count}</span>
          </button>
        ))}
        <button
          type="button"
          onClick={close}
          className="ml-auto rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
          aria-label={t("chat.closeReferencePreview")}
        >
          <X className="h-3.5 w-3.5" />
        </button>
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {details.tab === "graph" && (
          <div className="space-y-3 p-3">
            {factCount > 0 ? (
              <AnswerFactGraph references={references} onOpenEvidence={details.openReference} canvasClassName="h-[420px]" />
            ) : (
              <p className="text-xs text-muted-foreground">{t("chat.noFacts")}</p>
            )}
            {hasWikiGraph && (
              <div>
                <div className="mb-1 text-[11px] font-medium">{t("chat.wikiLinks")}</div>
                <ReferenceKnowledgeGraph references={references} onOpenReference={details.openReference} />
              </div>
            )}
          </div>
        )}
        {details.tab === "sources" &&
          sources.map((reference, index) => (
            <SourceItem key={`${reference.path}-${index}`} reference={reference} index={index} onOpen={details.openReference} />
          ))}
        {details.tab === "figures" && (
          <div className="p-3">
            <AnswerFigures references={figures} onOpenFigure={details.openReference} large />
          </div>
        )}
      </div>
    </aside>
  )
}
