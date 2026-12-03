import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { Pencil, Trash2, Check, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { useWikiStore } from "@/stores/wiki-store"
import { addMemory, deleteAllMemories, deleteMemory, listMemories, updateMemory, type AgentMemory } from "@/lib/memory"

/**
 * What the assistant remembers for this project: statements the user asked
 * it to remember ("remember that …", "from now on …") and memories added
 * through the API or MCP. Users can add, edit and delete every memory.
 */
export function MemoryPanel() {
  const { t } = useTranslation()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const [memories, setMemories] = useState<AgentMemory[]>([])
  const [showReplaced, setShowReplaced] = useState(false)
  const [draft, setDraft] = useState("")
  const [editing, setEditing] = useState<{ id: number; text: string } | null>(null)
  const [confirmAll, setConfirmAll] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      setMemories(await listMemories(projectPath, showReplaced))
      setError(null)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }, [projectPath, showReplaced])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const act = async (action: () => Promise<unknown>) => {
    try {
      await action()
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  if (!projectPath) return null
  return (
    <div className="space-y-2 rounded-md border border-dashed p-3">
      <div className="text-sm font-medium">{t("settings.sections.embedding.memoryTitle")}</div>
      <p className="text-xs text-muted-foreground">{t("settings.sections.embedding.memoryHint")}</p>
      <form
        className="flex gap-2"
        onSubmit={(e) => {
          e.preventDefault()
          const text = draft.trim()
          if (!text) return
          void act(async () => {
            await addMemory(projectPath, text)
            setDraft("")
          })
        }}
      >
        <Input
          className="h-8 text-xs"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          placeholder={t("settings.sections.embedding.memoryPlaceholder")}
        />
        <Button size="sm" type="submit" disabled={!draft.trim()}>
          {t("settings.sections.embedding.memoryAdd")}
        </Button>
      </form>
      {error && <div className="text-xs text-destructive">{error}</div>}
      {memories.length === 0 ? (
        <p className="text-xs text-muted-foreground">{t("settings.sections.embedding.memoryEmpty")}</p>
      ) : (
        <ul className="max-h-72 divide-y overflow-auto rounded border text-xs">
          {memories.map((memory) => (
            <li key={memory.id} className={`flex items-start gap-2 px-2 py-1.5 ${memory.validTo ? "opacity-50" : ""}`}>
              <span className="mt-0.5 shrink-0 rounded border px-1 text-[10px] text-muted-foreground">
                {memory.kind.replace("_", " ")}
              </span>
              {editing?.id === memory.id ? (
                <form
                  className="flex min-w-0 flex-1 gap-1"
                  onSubmit={(e) => {
                    e.preventDefault()
                    void act(async () => {
                      await updateMemory(projectPath, memory.id, editing.text)
                      setEditing(null)
                    })
                  }}
                >
                  <Input className="h-7 text-xs" value={editing.text} onChange={(e) => setEditing({ id: memory.id, text: e.target.value })} autoFocus />
                  <button type="submit" className="rounded p-1 hover:bg-accent" aria-label={t("settings.sections.embedding.memorySave")}>
                    <Check className="h-3.5 w-3.5" />
                  </button>
                  <button type="button" className="rounded p-1 hover:bg-accent" onClick={() => setEditing(null)} aria-label={t("settings.sections.embedding.memoryCancel")}>
                    <X className="h-3.5 w-3.5" />
                  </button>
                </form>
              ) : (
                <div className="min-w-0 flex-1">
                  <div className="leading-snug">{memory.content}</div>
                  <div className="text-[10px] text-muted-foreground">
                    {memory.origin === "agent_inferred" ? t("settings.sections.embedding.memoryInferred") : t("settings.sections.embedding.memoryStated")}
                    {" · "}
                    {(memory.validFrom ?? memory.updatedAt).slice(0, 10)}
                    {memory.userId && ` · ${memory.userId}`}
                    {memory.validTo && ` · ${t("settings.sections.embedding.memoryReplaced", { at: memory.validTo.slice(0, 10) })}`}
                  </div>
                </div>
              )}
              {editing?.id !== memory.id && !memory.validTo && (
                <button
                  type="button"
                  className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-foreground"
                  onClick={() => setEditing({ id: memory.id, text: memory.content })}
                  aria-label={t("settings.sections.embedding.memoryEdit")}
                >
                  <Pencil className="h-3.5 w-3.5" />
                </button>
              )}
              <button
                type="button"
                className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-destructive"
                onClick={() => void act(() => deleteMemory(projectPath, memory.id))}
                aria-label={t("settings.sections.embedding.memoryDelete")}
              >
                <Trash2 className="h-3.5 w-3.5" />
              </button>
            </li>
          ))}
        </ul>
      )}
      <div className="flex flex-wrap items-center gap-3 text-xs">
        <label className="inline-flex items-center gap-1">
          <input type="checkbox" checked={showReplaced} onChange={(e) => setShowReplaced(e.target.checked)} />
          {t("settings.sections.embedding.memoryShowReplaced")}
        </label>
        {memories.length > 0 &&
          (confirmAll ? (
            <span className="ml-auto inline-flex items-center gap-2">
              {t("settings.sections.embedding.memoryDeleteAllConfirm", { count: memories.length })}
              <Button
                size="sm"
                variant="destructive"
                onClick={() =>
                  void act(async () => {
                    await deleteAllMemories(projectPath)
                    setConfirmAll(false)
                  })
                }
              >
                {t("settings.sections.embedding.memoryDeleteAll")}
              </Button>
              <Button size="sm" variant="outline" onClick={() => setConfirmAll(false)}>
                {t("settings.sections.embedding.memoryCancel")}
              </Button>
            </span>
          ) : (
            <Button size="sm" variant="outline" className="ml-auto" onClick={() => setConfirmAll(true)}>
              {t("settings.sections.embedding.memoryDeleteAll")}
            </Button>
          ))}
      </div>
    </div>
  )
}
