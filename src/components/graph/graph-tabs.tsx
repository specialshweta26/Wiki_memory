import { useState } from "react"
import { useTranslation } from "react-i18next"
import { GraphView } from "@/components/graph/graph-view"
import { EvidenceGraphView } from "@/components/graph/evidence-graph-view"

type GraphMode = "wiki" | "evidence"

const STORAGE_KEY = "llm-wiki:graph-mode"

function initialMode(): GraphMode {
  try {
    return localStorage.getItem(STORAGE_KEY) === "evidence" ? "evidence" : "wiki"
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
        {(["wiki", "evidence"] as const).map((value) => (
          <button
            key={value}
            type="button"
            onClick={() => choose(value)}
            className={`rounded-md px-2 py-1 ${
              mode === value ? "bg-primary text-primary-foreground" : "text-muted-foreground hover:bg-accent"
            }`}
          >
            {value === "wiki" ? t("graph.modeWiki") : t("graph.modeEvidence")}
          </button>
        ))}
      </div>
      <div className="min-h-0 flex-1">{mode === "wiki" ? <GraphView /> : <EvidenceGraphView />}</div>
    </div>
  )
}
