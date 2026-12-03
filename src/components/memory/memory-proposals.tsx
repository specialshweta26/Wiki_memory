import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { Brain, Check, Pencil, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useWikiStore } from "@/stores/wiki-store"
import { approveMemory, listMemories, listProposals, memoryDay, rejectMemory, type AgentMemory } from "@/lib/memory"

/**
 * Proposed memories (inferred from chat while "Ask before keeping inferred
 * memories" is on), shown at the top of the Review tab. Nothing here is used
 * in answers until approved; approving a proposal that replaces an older
 * memory closes the older one.
 */
export function MemoryProposals() {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const [proposals, setProposals] = useState<AgentMemory[]>([])
  const [current, setCurrent] = useState<Record<number, string>>({})
  const [editing, setEditing] = useState<{ id: number; text: string } | null>(null)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      const list = await listProposals(projectPath)
      setProposals(list)
      // The memory a proposal would replace, to show what changes.
      const replaces = list.map((p) => Number(p.metadata?.replaces)).filter((id) => Number.isFinite(id) && id > 0)
      if (replaces.length > 0) {
        const active = await listMemories(projectPath, false)
        setCurrent(Object.fromEntries(active.filter((m) => replaces.includes(m.id)).map((m) => [m.id, m.content])))
      }
      setError(null)
    } catch (err) {
      // Memory needs the source index; without it there are no proposals.
      setProposals([])
      setError(err instanceof Error ? err.message : String(err))
    }
  }, [projectPath])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const act = async (action: () => Promise<unknown>) => {
    try {
      await action()
      setEditing(null)
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  // Nothing to review (or memory is off): the Review tab shows only its own items.
  if (!projectPath || proposals.length === 0) return null

  return (
    <section className="border-b px-4 py-3">
      <h3 className="flex items-center gap-2 text-xs font-semibold">
        <Brain className="h-3.5 w-3.5" />
        {t("memory.review.title")}
        <span className="rounded-full bg-primary px-2 py-0.5 text-[10px] text-primary-foreground">{proposals.length}</span>
      </h3>
      <p className="mt-1 text-[11px] text-muted-foreground">{t("memory.review.hint")}</p>
      {error && <div className="mt-2 text-xs text-destructive">{error}</div>}
      <ul className="mt-2 space-y-2">
        {proposals.map((p) => {
          const replaces = Number(p.metadata?.replaces)
          return (
            <li key={p.id} className="rounded-lg border p-2 text-xs">
              {editing?.id === p.id ? (
                <Input className="h-7 text-xs" value={editing.text} onChange={(e) => setEditing({ id: p.id, text: e.target.value })} autoFocus />
              ) : (
                <div className="leading-snug">{p.content}</div>
              )}
              <div className="mt-1 flex flex-wrap gap-x-2 text-[10px] text-muted-foreground">
                <span className="rounded bg-muted px-1.5 py-0.5">{t(`memory.kinds.${p.kind}`, { defaultValue: p.kind })}</span>
                {p.validFrom && <span>{t("memory.since", { date: memoryDay(p.validFrom) })}</span>}
                {current[replaces] && <span>{t("memory.review.replaces", { text: current[replaces] })}</span>}
              </div>
              {p.quote && <blockquote className="mt-1 border-l-2 pl-2 text-[11px] italic text-muted-foreground">{p.quote}</blockquote>}
              <div className="mt-2 flex gap-1">
                <Button
                  size="sm"
                  className="h-7 text-xs"
                  onClick={() => void act(() => approveMemory(projectPath, p.id, editing?.id === p.id ? editing.text : undefined))}
                >
                  <Check className="mr-1 h-3.5 w-3.5" />
                  {t("memory.review.approve")}
                </Button>
                {editing?.id !== p.id && (
                  <Button size="sm" variant="outline" className="h-7 text-xs" onClick={() => setEditing({ id: p.id, text: p.content })}>
                    <Pencil className="mr-1 h-3.5 w-3.5" />
                    {t("memory.edit")}
                  </Button>
                )}
                <Button size="sm" variant="ghost" className="h-7 text-xs text-destructive" onClick={() => void act(() => rejectMemory(projectPath, p.id))}>
                  <X className="mr-1 h-3.5 w-3.5" />
                  {t("memory.review.reject")}
                </Button>
              </div>
            </li>
          )
        })}
      </ul>
    </section>
  )
}
