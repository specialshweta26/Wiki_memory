import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { invoke } from "@tauri-apps/api/core"
import { Button } from "@/components/ui/button"
import { useWikiStore } from "@/stores/wiki-store"

/** graph_quality::health (src-tauri/src/commands/graph_quality.rs). */
export interface GraphHealth {
  entities: number
  currentFacts: number
  provenanceCoverage: number
  factsWithoutSource: number
  endedFacts: number
  openConflicts: number
  duplicateCandidates: number
  placeholders: number
  orphanEntities: number
  merges: number
  byOrigin: Record<string, { sources: number; facts: number }>
  functionalRelations: string[]
}

interface Statement {
  factId: number
  value: string | null
  date: string | null
  until: string | null
  statement: string
  sources: string[]
}

interface Conflict {
  id: number
  subject: string
  predicate: string
  statements: Statement[]
}

interface Candidate {
  a: number
  aName: string
  aType: string
  b: number
  bName: string
  bType: string
  signal: "alias" | "suffix" | "sound"
  score: number
}

interface MergeLog {
  id: number
  kept: string | null
  merged: string | null
  reason: string
  method: string
  at: string | null
  moved: number
  folded: number
  undone: boolean
}

/** Coverage colour: green when nearly every fact cites a source. */
export function coverageTone(pct: number): "good" | "warn" | "bad" {
  return pct >= 95 ? "good" : pct >= 80 ? "warn" : "bad"
}

/**
 * Settings → Graph health: how trustworthy the knowledge graph is (sources
 * behind facts, contradictions, duplicates) and the tools to fix it
 * (plans/reliable-knowledge-graph.md, gaps 4, 5 and 8).
 */
export function GraphHealthSection() {
  const { t } = useTranslation()
  const project = useWikiStore((s) => s.project)
  const projectPath = project?.path ?? null
  const [health, setHealth] = useState<GraphHealth | null>(null)
  const [conflicts, setConflicts] = useState<Conflict[]>([])
  const [candidates, setCandidates] = useState<Candidate[]>([])
  const [merges, setMerges] = useState<MergeLog[]>([])
  const [busy, setBusy] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(
    async (check = false) => {
      if (!projectPath) return
      try {
        const [h, c, d] = await Promise.all([
          invoke<GraphHealth>("kg_health", { projectPath }),
          invoke<{ conflicts: Conflict[] }>("kg_conflicts", { projectPath, check }),
          invoke<{ candidates: Candidate[]; merges: MergeLog[] }>("kg_duplicates", { projectPath }),
        ])
        setHealth(h)
        setConflicts(c.conflicts)
        setCandidates(d.candidates)
        setMerges(d.merges)
        setError(null)
      } catch (err) {
        setError(err instanceof Error ? err.message : String(err))
      }
    },
    [projectPath],
  )

  useEffect(() => {
    void refresh()
  }, [refresh])

  const act = async (label: string, action: () => Promise<unknown>, done?: (result: unknown) => string | null) => {
    setBusy(label)
    try {
      const result = await action()
      setNote(done ? done(result) : null)
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(null)
    }
  }

  if (!projectPath) return null
  const tone = health ? coverageTone(health.provenanceCoverage) : "good"

  return (
    <div className="space-y-6">
      <div>
        <h2 className="text-lg font-semibold">{t("graphHealth.title")}</h2>
        <p className="mt-1 text-sm text-muted-foreground">{t("graphHealth.subtitle")}</p>
      </div>
      {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}
      {note && <div className="rounded-md border px-3 py-2 text-xs">{note}</div>}

      {health && (
        <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
          <Stat label={t("graphHealth.coverage")} value={`${health.provenanceCoverage}%`} tone={tone} hint={t("graphHealth.coverageHint", { count: health.factsWithoutSource })} />
          <Stat label={t("graphHealth.facts")} value={health.currentFacts} hint={t("graphHealth.entities", { count: health.entities })} />
          <Stat label={t("graphHealth.conflicts")} value={health.openConflicts} tone={health.openConflicts ? "warn" : "good"} hint={t("graphHealth.ended", { count: health.endedFacts })} />
          <Stat label={t("graphHealth.duplicates")} value={health.duplicateCandidates} tone={health.duplicateCandidates ? "warn" : "good"} hint={t("graphHealth.merges", { count: health.merges })} />
          <Stat label={t("graphHealth.placeholders")} value={health.placeholders} hint={t("graphHealth.placeholdersHint")} />
          <Stat label={t("graphHealth.orphans")} value={health.orphanEntities} />
          {Object.entries(health.byOrigin).map(([origin, v]) => (
            <Stat key={origin} label={t(`graphHealth.origin.${origin}`, { defaultValue: origin })} value={v.facts} hint={t("graphHealth.sources", { count: v.sources })} />
          ))}
        </div>
      )}

      <section className="space-y-2">
        <div className="flex items-center justify-between gap-2">
          <h3 className="text-sm font-semibold">{t("graphHealth.conflictsTitle")}</h3>
          <Button size="sm" variant="outline" className="h-7 text-xs" disabled={busy !== null} onClick={() => void act("check", () => refresh(true))}>
            {t("graphHealth.check")}
          </Button>
        </div>
        <p className="text-xs text-muted-foreground">{t("graphHealth.conflictsHint", { relations: health?.functionalRelations.slice(0, 8).join(", ") ?? "" })}</p>
        {conflicts.length === 0 ? (
          <p className="text-xs text-muted-foreground">{t("graphHealth.noConflicts")}</p>
        ) : (
          conflicts.map((c) => (
            <div key={c.id} className="rounded-md border p-3 text-sm">
              <div className="font-medium">
                {c.subject} · <code>{c.predicate}</code>
              </div>
              <ul className="mt-2 space-y-1">
                {c.statements.map((s) => (
                  <li key={s.factId} className="flex items-start justify-between gap-2 text-xs">
                    <span className="min-w-0">
                      <span className="font-medium">{s.value ?? "—"}</span>
                      {s.date && <span className="text-muted-foreground"> · {s.date}</span>}
                      {s.sources.length > 0 && <span className="block truncate text-muted-foreground">{s.sources.join(", ")}</span>}
                    </span>
                    <Button size="sm" variant="ghost" className="h-6 shrink-0 text-xs" disabled={busy !== null} onClick={() => void act(`keep-${s.factId}`, () => invoke("kg_resolve_conflict", { projectPath, conflictId: c.id, keepFact: s.factId }))}>
                      {t("graphHealth.keepThis")}
                    </Button>
                  </li>
                ))}
              </ul>
            </div>
          ))
        )}
      </section>

      <section className="space-y-2">
        <div className="flex items-center justify-between gap-2">
          <h3 className="text-sm font-semibold">{t("graphHealth.duplicatesTitle")}</h3>
          <Button
            size="sm"
            variant="outline"
            className="h-7 text-xs"
            disabled={busy !== null || candidates.length === 0}
            onClick={() =>
              void act(
                "review",
                () => invoke("kg_resolve_duplicates", { projectPath, projectId: project?.id ?? "", apply: true }),
                (r) => {
                  const o = r as { reviewed: number; merged: unknown[]; keptApart: number; suggested: unknown[] }
                  return t("graphHealth.reviewed", { reviewed: o.reviewed, merged: o.merged.length, apart: o.keptApart, suggested: o.suggested.length })
                },
              )
            }
          >
            {busy === "review" ? t("graphHealth.reviewing") : t("graphHealth.review")}
          </Button>
        </div>
        <p className="text-xs text-muted-foreground">{t("graphHealth.duplicatesHint")}</p>
        {candidates.length === 0 ? (
          <p className="text-xs text-muted-foreground">{t("graphHealth.noDuplicates")}</p>
        ) : (
          <ul className="space-y-1">
            {candidates.slice(0, 50).map((c) => (
              <li key={`${c.a}-${c.b}`} className="flex items-center justify-between gap-2 rounded-md border px-3 py-2 text-xs">
                <span className="min-w-0">
                  <span className="font-medium">{c.aName}</span> <span className="text-muted-foreground">({c.aType})</span> ⇄ <span className="font-medium">{c.bName}</span>{" "}
                  <span className="text-muted-foreground">({c.bType})</span>
                  <span className="ml-2 rounded bg-muted px-1.5 py-0.5 text-[10px]">{t(`graphHealth.signal.${c.signal}`)}</span>
                </span>
                <span className="flex shrink-0 gap-1">
                  <Button size="sm" variant="outline" className="h-6 text-xs" disabled={busy !== null} onClick={() => void act(`merge-${c.a}-${c.b}`, () => invoke("kg_merge_entities", { projectPath, keep: c.a, merge: c.b, reason: `${c.signal}: merged by hand` }))}>
                    {t("graphHealth.merge")}
                  </Button>
                  <Button size="sm" variant="ghost" className="h-6 text-xs" disabled={busy !== null} onClick={() => void act(`apart-${c.a}-${c.b}`, () => invoke("kg_keep_apart", { projectPath, a: c.a, b: c.b }))}>
                    {t("graphHealth.keepApart")}
                  </Button>
                </span>
              </li>
            ))}
          </ul>
        )}
      </section>

      {merges.length > 0 && (
        <section className="space-y-2">
          <h3 className="text-sm font-semibold">{t("graphHealth.mergeLog")}</h3>
          <ul className="space-y-1">
            {merges.slice(0, 30).map((m) => (
              <li key={m.id} className="flex items-center justify-between gap-2 rounded-md border px-3 py-2 text-xs">
                <span className="min-w-0">
                  <span className="font-medium">{m.merged}</span> → <span className="font-medium">{m.kept ?? "—"}</span>
                  <span className="text-muted-foreground"> · {m.method} · {m.at} · {t("graphHealth.movedFolded", { moved: m.moved, folded: m.folded })}</span>
                  {m.reason && <span className="block truncate text-muted-foreground">{m.reason}</span>}
                </span>
                {m.undone ? (
                  <span className="shrink-0 text-muted-foreground">{t("graphHealth.undone")}</span>
                ) : (
                  <Button size="sm" variant="ghost" className="h-6 shrink-0 text-xs" disabled={busy !== null} onClick={() => void act(`undo-${m.id}`, () => invoke("kg_unmerge", { projectPath, mergeId: m.id }))}>
                    {t("graphHealth.undo")}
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

function Stat({ label, value, hint, tone }: { label: string; value: number | string; hint?: string; tone?: "good" | "warn" | "bad" }) {
  const color = tone === "bad" ? "text-destructive" : tone === "warn" ? "text-amber-600 dark:text-amber-400" : ""
  return (
    <div className="rounded-md border p-3">
      <div className="text-[11px] text-muted-foreground">{label}</div>
      <div className={`text-lg font-semibold ${color}`}>{value}</div>
      {hint && <div className="text-[10px] text-muted-foreground">{hint}</div>}
    </div>
  )
}
