import { useCallback, useEffect, useMemo, useState } from "react"
import { useTranslation } from "react-i18next"
import { Check, ChevronDown, ChevronRight, Download, History, MessageSquare, Pencil, RefreshCw, Sparkles, Trash2, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { MarkdownContent } from "@/components/chat/chat-message"
import { useWikiStore } from "@/stores/wiki-store"
import { useChatStore } from "@/stores/chat-store"
import { useAppDialog } from "@/stores/app-dialog-store"
import { MemoryGraph } from "@/components/memory/memory-graph"
import {
  MEMORY_KINDS,
  addMemory,
  deleteMemory,
  downloadText,
  exportMemoriesJson,
  listMemories,
  listProposals,
  memoryHistory,
  memoryProfile,
  updateMemory,
  type AgentMemory,
  type MemoryHistoryEntry,
  type MemoryKind,
  type MemoryProfile,
  type OriginFilter,
  filterMemories,
  memoryDay,
} from "@/lib/memory"

/**
 * Memory view: everything the assistant remembers for the current person and
 * project, with their profile, and full control (add, edit, delete, export,
 * history, the chat it came from). Memories are fallible context, never
 * evidence; proposals wait in the Review tab.
 */
export function MemoryView() {
  const { t } = useTranslation()
  const dialog = useAppDialog()
  const projectPath = useWikiStore((s) => s.project?.path ?? null)
  const setActiveView = useWikiStore((s) => s.setActiveView)
  const conversations = useChatStore((s) => s.conversations)
  const setActiveConversation = useChatStore((s) => s.setActiveConversation)
  const [memories, setMemories] = useState<AgentMemory[]>([])
  const [proposalCount, setProposalCount] = useState(0)
  const [showReplaced, setShowReplaced] = useState(false)
  const [query, setQuery] = useState("")
  const [kind, setKind] = useState<MemoryKind | "all">("all")
  const [origin, setOrigin] = useState<OriginFilter>("all")
  const [draft, setDraft] = useState("")
  const [draftKind, setDraftKind] = useState<MemoryKind>("fact")
  const [editing, setEditing] = useState<{ id: number; text: string } | null>(null)
  const [expanded, setExpanded] = useState<number | null>(null)
  const [history, setHistory] = useState<Record<number, MemoryHistoryEntry[]>>({})
  const [profile, setProfile] = useState<MemoryProfile | null>(null)
  const [profileBusy, setProfileBusy] = useState(false)
  const [profileOpen, setProfileOpen] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [loading, setLoading] = useState(false)
  const [mode, setMode] = useState<"list" | "graph">(() => {
    try {
      return localStorage.getItem("llm-wiki:memory-mode") === "graph" ? "graph" : "list"
    } catch {
      return "list"
    }
  })
  const chooseMode = (next: "list" | "graph") => {
    setMode(next)
    try {
      localStorage.setItem("llm-wiki:memory-mode", next)
    } catch {
      // per-viewer convenience only
    }
  }

  const refresh = useCallback(async () => {
    if (!projectPath) return
    setLoading(true)
    try {
      const [list, proposals] = await Promise.all([listMemories(projectPath, showReplaced), listProposals(projectPath).catch(() => [])])
      setMemories(list)
      setProposalCount(proposals.length)
      setError(null)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setLoading(false)
    }
  }, [projectPath, showReplaced])

  const loadProfile = useCallback(
    async (rebuild: boolean) => {
      if (!projectPath) return
      setProfileBusy(true)
      try {
        setProfile(await memoryProfile(projectPath, rebuild))
      } catch (err) {
        setError(err instanceof Error ? err.message : String(err))
      } finally {
        setProfileBusy(false)
      }
    },
    [projectPath],
  )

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

  const visible = useMemo(() => filterMemories(memories, query, kind, origin), [memories, query, kind, origin])

  const toggleDetails = async (memory: AgentMemory) => {
    if (expanded === memory.id) {
      setExpanded(null)
      return
    }
    setExpanded(memory.id)
    if (projectPath && !history[memory.id]) {
      try {
        const entries = await memoryHistory(projectPath, memory.id)
        setHistory((prev) => ({ ...prev, [memory.id]: entries }))
      } catch {
        // History is extra detail; the row still works without it.
      }
    }
  }

  const openChat = (sessionId: string) => {
    setActiveConversation(sessionId)
    setActiveView("chat")
  }

  const confirmDelete = async (memory: AgentMemory) => {
    const ok = await dialog.confirm({ message: t("memory.confirmDelete"), confirmLabel: t("memory.delete"), variant: "destructive" })
    if (ok && projectPath) await act(() => deleteMemory(projectPath, memory.id))
  }

  if (!projectPath) return null

  return (
    <div className="flex h-full flex-col">
      <div className="border-b px-4 py-3">
        <div className="flex items-center justify-between gap-2">
          <h2 className="text-sm font-semibold">
            {t("memory.title")}
            <span className="ml-2 text-xs font-normal text-muted-foreground">{t("memory.count", { count: memories.length })}</span>
          </h2>
          <div className="flex items-center gap-1">
            <div className="mr-1 flex items-center gap-0.5 rounded-md border p-0.5 text-xs">
              {(["list", "graph"] as const).map((value) => (
                <button
                  key={value}
                  type="button"
                  onClick={() => chooseMode(value)}
                  className={`rounded px-2 py-0.5 ${mode === value ? "bg-primary text-primary-foreground" : "text-muted-foreground hover:bg-accent"}`}
                >
                  {value === "list" ? t("memory.viewList") : t("memory.viewGraph")}
                </button>
              ))}
            </div>
            <Button variant="ghost" size="sm" className="h-7 text-xs" onClick={() => void refresh()} disabled={loading}>
              <RefreshCw className={`mr-1 h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
              {t("memory.refresh")}
            </Button>
            <Button
              variant="ghost"
              size="sm"
              className="h-7 text-xs"
              disabled={memories.length === 0}
              onClick={() => downloadText(`memories-${new Date().toISOString().slice(0, 10)}.json`, exportMemoriesJson(memories))}
            >
              <Download className="mr-1 h-3.5 w-3.5" />
              {t("memory.export")}
            </Button>
          </div>
        </div>
        <p className="mt-1 text-xs text-muted-foreground">{t("memory.subtitle")}</p>
      </div>

      {mode === "graph" ? (
        <MemoryGraph
          projectPath={projectPath}
          chatExists={(id) => conversations.some((c) => c.id === id)}
          onOpenChat={openChat}
        />
      ) : (
      <div className="flex-1 space-y-3 overflow-y-auto px-4 py-3">
        {error && <div className="rounded-md border border-destructive/40 px-3 py-2 text-xs text-destructive">{error}</div>}

        {proposalCount > 0 && (
          <div className="flex items-center justify-between rounded-md border border-primary/40 bg-primary/5 px-3 py-2 text-xs">
            <span>{t("memory.proposalsBanner", { count: proposalCount })}</span>
            <Button size="sm" variant="outline" className="h-7 text-xs" onClick={() => setActiveView("review")}>
              {t("memory.openReview")}
            </Button>
          </div>
        )}

        <section className="rounded-md border">
          <div className="flex items-center justify-between px-3 py-2">
            <button type="button" className="flex items-center gap-1 text-xs font-medium" onClick={() => setProfileOpen((v) => !v)}>
              {profileOpen ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
              <Sparkles className="h-3.5 w-3.5" />
              {t("memory.profile")}
              {profile?.cached && <span className="ml-1 font-normal text-muted-foreground">· {t("memory.profileCached")}</span>}
            </button>
            <Button
              size="sm"
              variant="outline"
              className="h-7 text-xs"
              disabled={profileBusy || memories.length === 0}
              onClick={() => void loadProfile(profile !== null)}
            >
              {profileBusy ? t("memory.profileBuilding") : profile ? t("memory.profileRebuild") : t("memory.profileBuild")}
            </Button>
          </div>
          {profileOpen && (
            <div className="border-t px-3 py-2 text-xs">
              {profile?.content ? (
                <MarkdownContent content={profile.content} />
              ) : (
                <p className="text-muted-foreground">{profile ? t("memory.profileEmpty") : t("memory.profileHint")}</p>
              )}
            </div>
          )}
        </section>

        <form
          className="flex gap-2"
          onSubmit={(e) => {
            e.preventDefault()
            const text = draft.trim()
            if (!text) return
            void act(async () => {
              await addMemory(projectPath, text, draftKind)
              setDraft("")
            })
          }}
        >
          <Input className="h-8 text-xs" value={draft} onChange={(e) => setDraft(e.target.value)} placeholder={t("memory.addPlaceholder")} />
          <select
            aria-label={t("memory.allKinds")}
            className="h-8 rounded-md border bg-background px-2 text-xs"
            value={draftKind}
            onChange={(e) => setDraftKind(e.target.value as MemoryKind)}
          >
            {MEMORY_KINDS.map((k) => (
              <option key={k} value={k}>
                {t(`memory.kinds.${k}`)}
              </option>
            ))}
          </select>
          <Button size="sm" type="submit" className="h-8" disabled={!draft.trim()}>
            {t("memory.add")}
          </Button>
        </form>

        <div className="flex flex-wrap items-center gap-2">
          <Input className="h-8 max-w-xs text-xs" value={query} onChange={(e) => setQuery(e.target.value)} placeholder={t("memory.search")} />
          <select
            aria-label={t("memory.allKinds")}
            className="h-8 rounded-md border bg-background px-2 text-xs"
            value={kind}
            onChange={(e) => setKind(e.target.value as MemoryKind | "all")}
          >
            <option value="all">{t("memory.allKinds")}</option>
            {MEMORY_KINDS.map((k) => (
              <option key={k} value={k}>
                {t(`memory.kinds.${k}`)}
              </option>
            ))}
          </select>
          <select
            aria-label={t("memory.allOrigins")}
            className="h-8 rounded-md border bg-background px-2 text-xs"
            value={origin}
            onChange={(e) => setOrigin(e.target.value as OriginFilter)}
          >
            <option value="all">{t("memory.allOrigins")}</option>
            <option value="user_stated">{t("memory.stated")}</option>
            <option value="agent_inferred">{t("memory.inferred")}</option>
          </select>
          <label className="flex items-center gap-1 text-xs text-muted-foreground">
            <input type="checkbox" className="h-3.5 w-3.5" checked={showReplaced} onChange={(e) => setShowReplaced(e.target.checked)} />
            {t("memory.showReplaced")}
          </label>
        </div>

        {memories.length === 0 ? (
          <p className="py-8 text-center text-xs text-muted-foreground">{t("memory.empty")}</p>
        ) : visible.length === 0 ? (
          <p className="py-8 text-center text-xs text-muted-foreground">{t("memory.noMatch")}</p>
        ) : (
          <ul className="divide-y rounded-md border">
            {visible.map((memory) => {
              const replaced = Boolean(memory.validTo)
              const chatExists = memory.sessionId && conversations.some((c) => c.id === memory.sessionId)
              return (
                <li key={memory.id} className={`px-3 py-2 text-xs ${replaced ? "opacity-60" : ""}`}>
                  {editing?.id === memory.id ? (
                    <form
                      className="flex items-center gap-1"
                      onSubmit={(e) => {
                        e.preventDefault()
                        const text = editing.text.trim()
                        if (!text) return
                        void act(async () => {
                          await updateMemory(projectPath, memory.id, text)
                          setEditing(null)
                        })
                      }}
                    >
                      <Input className="h-7 text-xs" value={editing.text} onChange={(e) => setEditing({ id: memory.id, text: e.target.value })} autoFocus />
                      <Button size="sm" type="submit" variant="ghost" className="h-7 px-2" aria-label={t("memory.save")}>
                        <Check className="h-3.5 w-3.5" />
                      </Button>
                      <Button size="sm" type="button" variant="ghost" className="h-7 px-2" aria-label={t("memory.cancel")} onClick={() => setEditing(null)}>
                        <X className="h-3.5 w-3.5" />
                      </Button>
                    </form>
                  ) : (
                    <div className="flex items-start gap-2">
                      <button type="button" className="mt-0.5 text-muted-foreground" onClick={() => void toggleDetails(memory)} aria-label={t("memory.history")}>
                        {expanded === memory.id ? <ChevronDown className="h-3.5 w-3.5" /> : <ChevronRight className="h-3.5 w-3.5" />}
                      </button>
                      <div className="min-w-0 flex-1">
                        <div className={`leading-snug ${replaced ? "line-through decoration-muted-foreground/60" : ""}`}>{memory.content}</div>
                        <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-[10px] text-muted-foreground">
                          <span className="rounded bg-muted px-1.5 py-0.5">{t(`memory.kinds.${memory.kind}`, { defaultValue: memory.kind })}</span>
                          <span>{memory.origin === "agent_inferred" ? t("memory.inferred") : t("memory.stated")}</span>
                          {memory.validFrom && <span>{t("memory.since", { date: memoryDay(memory.validFrom) })}</span>}
                          {replaced && <span>{t("memory.replacedSince", { date: memoryDay(memory.validTo) })}</span>}
                          {(memory.accessCount ?? 0) > 0 && <span>{t("memory.used", { count: memory.accessCount })}</span>}
                          {(memory.entities ?? []).slice(0, 6).map((name) => (
                            <span key={name} className="rounded border px-1">{name}</span>
                          ))}
                        </div>
                      </div>
                      {!replaced && (
                        <div className="flex shrink-0 items-center">
                          <Button size="sm" variant="ghost" className="h-7 px-2" aria-label={t("memory.edit")} onClick={() => setEditing({ id: memory.id, text: memory.content })}>
                            <Pencil className="h-3.5 w-3.5" />
                          </Button>
                          <Button size="sm" variant="ghost" className="h-7 px-2 text-destructive" aria-label={t("memory.delete")} onClick={() => void confirmDelete(memory)}>
                            <Trash2 className="h-3.5 w-3.5" />
                          </Button>
                        </div>
                      )}
                    </div>
                  )}
                  {expanded === memory.id && (
                    <div className="ml-6 mt-2 space-y-2 rounded-md bg-muted/40 p-2">
                      {memory.observedAt && <div className="text-[10px] text-muted-foreground">{t("memory.said", { date: memoryDay(memory.observedAt) })}</div>}
                      {memory.quote && (
                        <div>
                          <div className="text-[10px] font-medium text-muted-foreground">{t("memory.quote")}</div>
                          <blockquote className="border-l-2 pl-2 italic">{memory.quote}</blockquote>
                        </div>
                      )}
                      {chatExists && (
                        <Button size="sm" variant="outline" className="h-6 text-[10px]" onClick={() => openChat(memory.sessionId)}>
                          <MessageSquare className="mr-1 h-3 w-3" />
                          {t("memory.openChat")}
                        </Button>
                      )}
                      {(history[memory.id] ?? []).length > 0 && (
                        <div>
                          <div className="flex items-center gap-1 text-[10px] font-medium text-muted-foreground">
                            <History className="h-3 w-3" />
                            {t("memory.history")}
                          </div>
                          <ul className="mt-1 space-y-0.5">
                            {history[memory.id].map((h, i) => (
                              <li key={i} className="text-[10px]">
                                <span className="text-muted-foreground">{memoryDay(h.at)} · </span>
                                {t(`memory.events.${h.event}`, { defaultValue: h.event })}
                                {h.oldContent && h.newContent && h.oldContent !== h.newContent && (
                                  <span className="text-muted-foreground">: “{h.oldContent}” → “{h.newContent}”</span>
                                )}
                              </li>
                            ))}
                          </ul>
                        </div>
                      )}
                    </div>
                  )}
                </li>
              )
            })}
          </ul>
        )}
      </div>
      )}
    </div>
  )
}
