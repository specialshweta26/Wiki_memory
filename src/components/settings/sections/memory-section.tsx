import { useCallback, useEffect, useState } from "react"
import { useTranslation } from "react-i18next"
import { Brain, Download, Trash2 } from "lucide-react"
import { Button } from "@/components/ui/button"
import { useWikiStore } from "@/stores/wiki-store"
import { useAppDialog } from "@/stores/app-dialog-store"
import { useMemorySettings } from "@/lib/memory-settings"
import { deleteAllMemories, downloadText, exportMemoriesJson, listMemories, listProposals } from "@/lib/memory"

/**
 * Settings → Memory: whether chat learns about the person, whether what it
 * infers needs approval first, and export / delete-all of everything
 * remembered in this project. The switches apply at once (no Save button).
 */
export function MemorySection() {
  const { t } = useTranslation()
  const dialog = useAppDialog()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const setActiveView = useWikiStore((s) => s.setActiveView)
  const { learnFromChats, requireApproval, loaded, load, update } = useMemorySettings()
  const [counts, setCounts] = useState<{ stored: number; proposed: number } | null>(null)
  const [message, setMessage] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    if (!projectPath) return
    try {
      const [stored, proposed] = await Promise.all([listMemories(projectPath, true), listProposals(projectPath)])
      setCounts({ stored: stored.length, proposed: proposed.length })
      setError(null)
    } catch {
      setCounts(null)
      setError(t("memory.settings.needsIndex"))
    }
  }, [projectPath, t])

  useEffect(() => {
    if (!loaded) void load()
  }, [loaded, load])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const exportAll = async () => {
    if (!projectPath) return
    const memories = await listMemories(projectPath, true)
    downloadText(`memories-${new Date().toISOString().slice(0, 10)}.json`, exportMemoriesJson(memories))
  }

  const deleteAll = async () => {
    if (!projectPath) return
    const ok = await dialog.confirm({
      message: t("memory.settings.confirmDeleteAll"),
      confirmLabel: t("memory.settings.deleteAll"),
      variant: "destructive",
    })
    if (!ok) return
    try {
      const n = await deleteAllMemories(projectPath)
      setMessage(t("memory.settings.deleted", { count: n }))
      await refresh()
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  return (
    <div className="space-y-6">
      <div>
        <h2 className="text-lg font-semibold">{t("memory.title")}</h2>
        <p className="mt-1 text-sm text-muted-foreground">{t("memory.subtitle")}</p>
      </div>

      <label className="flex items-start gap-3">
        <input
          type="checkbox"
          className="mt-1 h-4 w-4"
          checked={learnFromChats}
          onChange={(e) => void update({ learnFromChats: e.target.checked })}
        />
        <span>
          <span className="block text-sm font-medium">{t("memory.settings.learn")}</span>
          <span className="block text-xs text-muted-foreground">{t("memory.settings.learnHint")}</span>
        </span>
      </label>

      <label className={`flex items-start gap-3 ${learnFromChats ? "" : "opacity-50"}`}>
        <input
          type="checkbox"
          className="mt-1 h-4 w-4"
          checked={requireApproval}
          disabled={!learnFromChats}
          onChange={(e) => void update({ requireApproval: e.target.checked })}
        />
        <span>
          <span className="block text-sm font-medium">{t("memory.settings.approval")}</span>
          <span className="block text-xs text-muted-foreground">{t("memory.settings.approvalHint")}</span>
        </span>
      </label>

      {projectPath && (
        <div className="space-y-3 rounded-md border p-3">
          {counts && (
            <div className="text-sm">
              {t("memory.settings.stored", { count: counts.stored })}
              {counts.proposed > 0 && <span className="text-muted-foreground"> · {t("memory.settings.proposed", { count: counts.proposed })}</span>}
            </div>
          )}
          {error && <div className="text-xs text-destructive">{error}</div>}
          {message && <div className="text-xs text-muted-foreground">{message}</div>}
          <div className="flex flex-wrap gap-2">
            <Button size="sm" variant="outline" onClick={() => setActiveView("memory")}>
              <Brain className="mr-1 h-4 w-4" />
              {t("memory.settings.openView")}
            </Button>
            <Button size="sm" variant="outline" disabled={!counts || counts.stored === 0} onClick={() => void exportAll()}>
              <Download className="mr-1 h-4 w-4" />
              {t("memory.settings.export")}
            </Button>
            <Button
              size="sm"
              variant="outline"
              className="text-destructive hover:text-destructive"
              disabled={!counts || counts.stored + counts.proposed === 0}
              onClick={() => void deleteAll()}
            >
              <Trash2 className="mr-1 h-4 w-4" />
              {t("memory.settings.deleteAll")}
            </Button>
          </div>
        </div>
      )}
    </div>
  )
}
