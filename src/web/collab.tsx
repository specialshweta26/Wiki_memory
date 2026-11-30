import { useCallback, useEffect, useRef, useState } from "react"
import { Bell, CheckCircle2, MessageSquare, RotateCcw, Trash2 } from "lucide-react"
import { listen } from "@tauri-apps/api/event"
import { serverJson, type ServerMe } from "@/web/shims/server"
import { timeAgo } from "@/web/admin-console"

/**
 * Comments under wiki pages and the notification bell for the hosted app
 * (see server/collab.rs). Server build only.
 */

interface Comment {
  id: number
  page: string
  body: string
  createdAt: string
  resolved: boolean
  author: { id: string; email: string; name: string }
}

function errorText(err: unknown) {
  return err instanceof Error ? err.message : String(err)
}

/** Project folder and page path (relative) for an absolute file path. */
export function pageInProject(projectPath: string, filePath: string): string | null {
  const root = projectPath.replace(/\/+$/, "")
  if (!filePath.startsWith(`${root}/`)) return null
  return filePath.slice(root.length + 1)
}

export function PageComments({ projectPath, filePath, me }: { projectPath: string; filePath: string; me: ServerMe | null }) {
  const page = pageInProject(projectPath, filePath)
  const [comments, setComments] = useState<Comment[]>([])
  const [draft, setDraft] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [showResolved, setShowResolved] = useState(false)
  const [expanded, setExpanded] = useState(false)

  const load = useCallback(async () => {
    if (!page) return
    try {
      const q = new URLSearchParams({ projectPath, page })
      setComments((await serverJson<{ comments: Comment[] }>(`/api/v1/comments?${q}`)).comments)
      setError(null)
    } catch (err) {
      setError(errorText(err))
    }
  }, [projectPath, page])

  useEffect(() => {
    void load()
  }, [load])

  // Someone else commenting on this page shows up without a reload.
  useEffect(() => {
    let off: (() => void) | undefined
    void listen("notification", (event) => {
      const kind = (event.payload as { kind?: string } | undefined)?.kind
      if (kind === "comment") void load()
    }).then((u) => {
      off = u
    })
    return () => off?.()
  }, [load])

  if (!page || !page.startsWith("wiki/")) return null
  const act = async (id: number, action: string) => {
    try {
      await serverJson(`/api/v1/comments/${id}`, { method: "POST", body: JSON.stringify({ projectPath, action }) })
      await load()
    } catch (err) {
      setError(errorText(err))
    }
  }
  const open = comments.filter((c) => !c.resolved)
  const resolved = comments.filter((c) => c.resolved)
  const shown = showResolved ? comments : open

  return (
    // Right padding keeps clear of the floating account chip and bell.
    <section className="shrink-0 border-t bg-muted/20 px-4 py-2 text-sm">
      <div className="flex items-center gap-2 pr-20">
        <button type="button" className="flex items-center gap-2" onClick={() => setExpanded(!expanded)} aria-expanded={expanded}>
          <MessageSquare className="h-4 w-4 text-muted-foreground" />
          <span className="font-medium">Comments</span>
          <span className="rounded-full bg-muted px-1.5 text-xs text-muted-foreground">{open.length}</span>
          <span className="text-xs text-muted-foreground">{expanded ? "Hide" : open.length ? "Show" : "Add one"}</span>
        </button>
        {expanded && resolved.length > 0 && (
          <button type="button" className="ml-auto text-xs text-muted-foreground underline" onClick={() => setShowResolved(!showResolved)}>
            {showResolved ? "Hide resolved" : `Show ${resolved.length} resolved`}
          </button>
        )}
      </div>
      {expanded && (
      <div className="mt-2 max-h-[40vh] overflow-auto pb-10">
      <ul className="space-y-2">
        {shown.map((c) => (
          <li key={c.id} className={`rounded-md border bg-background px-3 py-2 ${c.resolved ? "opacity-60" : ""}`}>
            <div className="mb-0.5 flex items-center gap-2 text-xs text-muted-foreground">
              <span className="font-medium text-foreground">{c.author.name || c.author.email}</span>
              <span title={new Date(c.createdAt).toLocaleString()}>{timeAgo(c.createdAt)}</span>
              {c.resolved && <span>· resolved</span>}
              <span className="ml-auto flex gap-1">
                <button
                  type="button"
                  className="rounded p-0.5 hover:bg-accent"
                  title={c.resolved ? "Reopen" : "Resolve"}
                  onClick={() => void act(c.id, c.resolved ? "reopen" : "resolve")}
                >
                  {c.resolved ? <RotateCcw className="h-3.5 w-3.5" /> : <CheckCircle2 className="h-3.5 w-3.5" />}
                </button>
                {(c.author.id === me?.user.id) && (
                  <button type="button" className="rounded p-0.5 hover:bg-accent hover:text-destructive" title="Delete" onClick={() => void act(c.id, "delete")}>
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                )}
              </span>
            </div>
            <p className="whitespace-pre-wrap leading-snug">{c.body}</p>
          </li>
        ))}
      </ul>
      <form
        className="mt-2 flex gap-2"
        onSubmit={async (e) => {
          e.preventDefault()
          if (!draft.trim()) return
          setBusy(true)
          try {
            await serverJson("/api/v1/comments", { method: "POST", body: JSON.stringify({ projectPath, page, body: draft }) })
            setDraft("")
            await load()
          } catch (err) {
            setError(errorText(err))
          } finally {
            setBusy(false)
          }
        }}
      >
        <textarea
          className="min-h-[2.25rem] flex-1 resize-y rounded-md border bg-background px-2 py-1.5 text-sm"
          rows={1}
          placeholder="Add a comment for people working on this page"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) (e.currentTarget.form as HTMLFormElement | null)?.requestSubmit()
          }}
        />
        <button type="submit" disabled={busy || !draft.trim()} className="self-end rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-50">
          Comment
        </button>
      </form>
      {error && <p className="mt-1 text-xs text-destructive">{error}</p>}
      </div>
      )}
    </section>
  )
}

interface NotificationItem {
  id: number
  kind: string
  title: string
  body: string
  createdAt: string
  read: boolean
}

/** Bell with unread count; opening it marks everything read. */
export function NotificationBell() {
  const [items, setItems] = useState<NotificationItem[]>([])
  const [unread, setUnread] = useState(0)
  const [open, setOpen] = useState(false)
  const panel = useRef<HTMLDivElement>(null)

  const load = useCallback(async () => {
    try {
      const body = await serverJson<{ notifications: NotificationItem[]; unread: number }>("/api/v1/notifications")
      setItems(body.notifications)
      setUnread(body.unread)
    } catch {
      // signed out or server restarting; the bell stays quiet
    }
  }, [])

  useEffect(() => {
    void load()
    let off: (() => void) | undefined
    void listen("notification", () => void load()).then((u) => {
      off = u
    })
    return () => off?.()
  }, [load])

  useEffect(() => {
    if (!open) return
    const close = (e: MouseEvent) => {
      if (panel.current && !panel.current.contains(e.target as Node)) setOpen(false)
    }
    document.addEventListener("mousedown", close)
    return () => document.removeEventListener("mousedown", close)
  }, [open])

  return (
    <div ref={panel} className="relative">
      <button
        type="button"
        aria-label={unread ? `${unread} unread notifications` : "Notifications"}
        className="relative rounded-full border bg-background/90 p-1.5 shadow-sm backdrop-blur hover:bg-accent"
        onClick={async () => {
          const next = !open
          setOpen(next)
          if (next && unread > 0) {
            await serverJson("/api/v1/notifications/read", { method: "POST", body: "{}" }).catch(() => undefined)
            setUnread(0)
          }
        }}
      >
        <Bell className="h-4 w-4" />
        {unread > 0 && (
          <span className="absolute -right-1 -top-1 min-w-[1.1rem] rounded-full bg-destructive px-1 text-center text-[10px] font-semibold leading-[1.1rem] text-destructive-foreground">
            {unread > 9 ? "9+" : unread}
          </span>
        )}
      </button>
      {open && (
        <div className="fixed bottom-14 right-3 z-50 w-80 max-w-[calc(100vw-1.5rem)] rounded-md border bg-popover text-popover-foreground shadow-lg">
          <div className="border-b px-3 py-2 text-sm font-medium">Notifications</div>
          <ul className="max-h-80 divide-y overflow-auto">
            {items.length === 0 && <li className="px-3 py-6 text-center text-sm text-muted-foreground">Nothing yet.</li>}
            {items.map((n) => (
              <li key={n.id} className={`px-3 py-2 text-sm ${n.read ? "" : "bg-primary/5"}`}>
                <div className="font-medium leading-snug">{n.title}</div>
                {n.body && <div className="line-clamp-2 text-xs text-muted-foreground">{n.body}</div>}
                <div className="mt-0.5 text-[10px] text-muted-foreground">{timeAgo(n.createdAt)}</div>
              </li>
            ))}
          </ul>
        </div>
      )}
    </div>
  )
}
