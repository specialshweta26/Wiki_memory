import { useState } from "react"
import { useTranslation } from "react-i18next"
import { GraphView } from "@/components/graph/graph-view"
import { EvidenceGraphView } from "@/components/graph/evidence-graph-view"
import { Neo4jView } from "@/components/graph/neo4j-view"

type GraphMode = "wiki" | "evidence" | "cypher"

/** Neo4j runs beside the hosted server only. */
const SERVER = typeof __LLM_WIKI_SERVER__ !== "undefined" && __LLM_WIKI_SERVER__
const MODES: GraphMode[] = SERVER ? ["wiki", "evidence", "cypher"] : ["wiki", "evidence"]

const STORAGE_KEY = "llm-wiki:graph-mode"

function initialMode(): GraphMode {
  try {
    const saved = localStorage.getItem(STORAGE_KEY) as GraphMode | null
    return saved && MODES.includes(saved) ? saved : "wiki"
  } catch {
    return "wiki"
  }
}

/** Switch between the wiki page graph and the evidence knowledge graph. */
export function GraphTabs() {
  const { t } = useTranslation()
  const [mode, setMode] = useState<GraphMode>(initialMode)
  const choose = (next: GraphMode) => {
    setMode(next)
    try {
      localStorage.setItem(STORAGE_KEY, next)
    } catch {
      // per-viewer convenience only
    }
  }
  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex shrink-0 items-center gap-1 border-b px-3 py-1.5 text-xs">
        {MODES.map((value) => (
          <button
            key={value}
            type="button"
            onClick={() => choose(value)}
            className={`rounded-md px-2 py-1 ${
              mode === value ? "bg-primary text-primary-foreground" : "text-muted-foreground hover:bg-accent"
            }`}
          >
            {value === "wiki" ? t("graph.modeWiki") : value === "evidence" ? t("graph.modeEvidence") : t("graph.modeCypher")}
          </button>
        ))}
      </div>
      <div className="min-h-0 flex-1">{mode === "wiki" ? <GraphView /> : mode === "evidence" ? <EvidenceGraphView /> : <Neo4jView />}</div>
    </div>
  )
}
