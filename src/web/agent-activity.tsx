import { useCallback, useEffect, useMemo, useState } from "react"
import { BookPlus, ChevronDown, ChevronRight, Download, RefreshCw, Trash2, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { serverJson } from "@/web/shims/server"
import { proposer } from "@/web/org-proposals"

/**
 * Agent activity (Admin console → Agent activity): every memory call agents
 * made through API keys or the web app, with the end user, agent, run,
 * session and conversation ids, what was written or served, status and
 * latency. Click an id to filter by it. API: `GET /api/v1/agent/activity`.
 */

export interface ActivityMemory {
  id: number
  text: string
  event?: string
  kind?: string
  status?: string
}

export interface ActivityItem {
  id: number
  at: string
  ownerId: string
  keyId: string
  keyKind: string
  projectId: string
  action: string
  userId: string
  agentId: string
  runId: string
  sessionId: string
  conversationId: string
  query: string
  status: number
  latencyMs: number
  eventId: string
  memoryIds: number[]
  detail: {
    written?: ActivityMemory[]
    served?: ActivityMemory[]
    said?: string
    reply?: string
    answer?: string
    error?: string
    extraction?: string
    messages?: number
    tokens?: number
    counts?: Record<string, number>
    assistant?: boolean
    async?: boolean
  } & Record<string, unknown>
}

interface Person {
  id: string
  email: string
  name: string
}

export type ActivityFilter = Partial<Record<"userId" | "agentId" | "sessionId" | "conversationId" | "action", string>>

const FILTER_FIELDS: Array<{ key: keyof ActivityFilter; label: string }> = [
  { key: "userId", label: "User" },
  { key: "agentId", label: "Agent" },
  { key: "conversationId", label: "Conversation" },
  { key: "sessionId", label: "Session" },
]

export const ACTIONS = ["clear", "capture", "remember", "context", "search", "answer", "list", "update", "delete", "forget", "episode", "org_propose", "org_search", "org_approve", "org_reject"]

/** The query string for a filter (empty values left out). */
export function activityQuery(filter: ActivityFilter, before?: number, limit = 100): string {
  const params = new URLSearchParams()
  for (const [key, value] of Object.entries(filter)) if (value) params.set(key, value)
  if (before) params.set("before", String(before))
  params.set("limit", String(limit))
  return params.toString()
}

/** One line on what the call did. */
export function summary(item: ActivityItem): string {
  const d = item.detail ?? {}
  if (d.error) return d.error
  const n = (list?: unknown[]) => list?.length ?? 0
  switch (item.action) {
    case "capture": {
      const kept = d.extraction === "PENDING" ? "extracting…" : `${n(d.written)} memor${n(d.written) === 1 ? "y" : "ies"} written`
      return `${d.messages ?? 0} message(s)${d.assistant ? " incl. the agent's reply" : ""} → ${kept}`
    }
    case "remember":
    case "episode":
    case "org_propose":
      return `${n(d.written)} memor${n(d.written) === 1 ? "y" : "ies"} written`
    case "context": {
      const c = d.counts ?? {}
      const parts = [`${c.memories ?? 0} memories`, `${c.messages ?? 0} messages`, `${c.facts ?? 0} facts`]
      if (c.commitments) parts.unshift(`${c.commitments} open commitment(s)`)
      return `served ${parts.join(", ")}${d.tokens ? ` · ${d.tokens} tokens` : ""}`
    }
    case "search":
    case "org_search":
    case "list":
      return `${n(d.served)} memor${n(d.served) === 1 ? "y" : "ies"} found`
    case "answer":
      return d.answer ? `answered: ${d.answer}` : "answered"
    case "clear": {
      const what = [item.userId && `user ${item.userId}`, item.agentId && `agent ${item.agentId}`].filter(Boolean).join(", ") || "all end users"
      return `cleared ${what}: ${Number(d.deleted ?? 0)} memories deleted`
    }
    default:
      return item.memoryIds.length ? `memory ${item.memoryIds.join(", ")}` : ""
  }
}

/** What the admin clears: every end user, one agent's memory, or one user's. */
export type ClearMode = "all" | "agent" | "user"

/** Beyond end users' memory: the people's own memory, the activity log. */
export interface ClearExtras {
  people?: boolean
  activity?: boolean
}

export type ClearBody = ({ all: true } | { agentId: string } | { userId: string }) & ClearExtras

/** The `POST /api/v1/agent/activity/clear` body, or null when nothing is named. */
export function clearRequest(mode: ClearMode, value: string, extras: ClearExtras = {}): ClearBody | null {
  const v = value.trim()
  const more: ClearExtras = {}
  if (extras.people) more.people = true
  if (extras.activity) more.activity = true
  if (mode === "all") return { all: true, ...more }
  if (!v) return null
  return mode === "agent" ? { agentId: v, ...more } : { userId: v, ...more }
}

/** The confirmation line for a clear. */
export function clearDescription(mode: ClearMode, value: string, extras: ClearExtras = {}): string {
  const v = value.trim()
  const whom = extras.people ? "end users and people" : "end users"
  let what =
    mode === "all"
      ? extras.people
        ? "all memory and conversation history in your organisation: every end user's and every person's, yours included"
        : "every end user's memory and conversation history, for every agent in your organisation"
      : mode === "agent"
        ? `everything agent “${v}” remembers about ${whom}`
        : `everything remembered about user “${v}”`
  if (extras.activity) what += ", and the matching agent activity log"
  return what
}

function ClearMemory({ items, filter, onCleared }: { items: ActivityItem[]; filter: ActivityFilter; onCleared: (message: string) => void }) {
  const [mode, setMode] = useState<ClearMode>("user")
  const [value, setValue] = useState("")
  const [confirming, setConfirming] = useState(false)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [people, setPeople] = useState(false)
  const [activity, setActivity] = useState(false)
  useEffect(() => {
    if (mode === "user" && filter.userId) setValue(filter.userId)
    if (mode === "agent" && filter.agentId) setValue(filter.agentId)
  }, [mode, filter.userId, filter.agentId])
  const known = useMemo(() => [...new Set(items.map((i) => (mode === "agent" ? i.agentId : i.userId)).filter(Boolean))].slice(0, 50), [items, mode])
  const extras = { people, activity }
  const request = clearRequest(mode, value, extras)
  const run = async () => {
    if (!request) return
    setBusy(true)
    setError(null)
    try {
      const out = await serverJson<{ deleted: number; endUsers: number; people?: number; activity?: number }>("/api/v1/agent/activity/clear", {
        method: "POST",
        body: JSON.stringify(request),
      })
      setConfirming(false)
      const parts = [`${out.endUsers} end user(s)`]
      if (out.people) parts.push(`${out.people} person(s)`)
      onCleared(`Deleted ${out.deleted} memories for ${parts.join(" and ")}${out.activity ? `, and ${out.activity} activity rows` : ""}.`)
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="rounded-md border border-destructive/30 p-2 text-sm">
      <div className="mb-1 font-medium">Clear agent memory</div>
      <p className="mb-2 text-xs text-muted-foreground">
        Deletes what agents remember about end users: memories, conversation history (kept messages) and profiles written through service keys. Tick the
        boxes to also delete people's own memory and the activity log.
      </p>
      <div className="flex flex-wrap items-end gap-2">
        <label className="flex flex-col gap-0.5">
          <span className="text-xs text-muted-foreground">Clear</span>
          <select
            aria-label="Clear what"
            className="h-8 rounded-md border bg-background px-2"
            value={mode}
            onChange={(e) => {
              setMode(e.target.value as ClearMode)
              setValue("")
              setConfirming(false)
            }}
          >
            <option value="user">one user</option>
            <option value="agent">one agent</option>
            <option value="all">everyone</option>
          </select>
        </label>
        {mode !== "all" && (
          <label className="flex flex-col gap-0.5">
            <span className="text-xs text-muted-foreground">{mode === "agent" ? "Agent id" : "User id"}</span>
            <Input
              className="h-8 w-48"
              list="clear-memory-ids"
              value={value}
              onChange={(e) => {
                setValue(e.target.value)
                setConfirming(false)
              }}
              placeholder={mode === "agent" ? "support-agent" : "cus_1001"}
            />
            <datalist id="clear-memory-ids">
              {known.map((k) => (
                <option key={k} value={k} />
              ))}
            </datalist>
          </label>
        )}
        <label className="flex items-center gap-1 text-xs">
          <input
            type="checkbox"
            checked={people}
            onChange={(e) => {
              setPeople(e.target.checked)
              setConfirming(false)
            }}
          />
          Also people's own memory
        </label>
        <label className="flex items-center gap-1 text-xs">
          <input
            type="checkbox"
            checked={activity}
            onChange={(e) => {
              setActivity(e.target.checked)
              setConfirming(false)
            }}
          />
          Also the activity log
        </label>
        {!confirming ? (
          <Button size="sm" variant="outline" type="button" disabled={!request || busy} onClick={() => setConfirming(true)}>
            <Trash2 className="mr-1 h-3.5 w-3.5" />
            Clear…
          </Button>
        ) : (
          <div className="flex flex-wrap items-center gap-2">
            <span className="text-xs">
              Permanently delete {clearDescription(mode, value, extras)}? This cannot be undone.
            </span>
            <Button size="sm" variant="destructive" type="button" disabled={busy} onClick={() => void run()}>
              Delete
            </Button>
            <Button size="sm" variant="ghost" type="button" disabled={busy} onClick={() => setConfirming(false)}>
              Cancel
            </Button>
          </div>
        )}
      </div>
      {error && <p className="mt-1 text-xs text-destructive">{error}</p>}
    </div>
  )
}

/** One exported conversation (`GET /api/v1/agent/activity/conversation`). */
export interface ConversationExport {
  id: string
  userIds: string[]
  agentIds: string[]
  turns: Array<{ role: string; content: string; at: string; agentId: string }>
  source: "messages" | "activity"
  markdown: string
}

/** A sync table name from an agent id: lowercase letters, digits, _ and -. */
export function syncTable(agentId: string | undefined): string {
  const slug = (agentId ?? "")
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 60)
  return slug || "agents"
}

/** The sync body that saves a conversation to a project as one source document (re-saving updates it). */
export function saveRequest(conv: ConversationExport) {
  const agent = conv.agentIds[0]
  const who = conv.userIds.length ? ` with ${conv.userIds.join(", ")}` : ""
  return {
    table: syncTable(agent),
    upserts: [
      {
        id: conv.id,
        title: `Conversation${agent ? ` (${agent})` : ""}${who} · ${conv.turns[0]?.at.slice(0, 10) ?? ""}`.trim(),
        content: conv.markdown,
        updatedAt: conv.turns[conv.turns.length - 1]?.at,
        metadata: { conversationId: conv.id, agentIds: conv.agentIds, userIds: conv.userIds, messages: conv.turns.length },
      },
    ],
  }
}

interface ProjectOption {
  id: string
  name: string
  current?: boolean
}

function ConversationActions({ id }: { id: string }) {
  const [projects, setProjects] = useState<ProjectOption[]>([])
  const [project, setProject] = useState("")
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    serverJson<{ projects: ProjectOption[] }>("/api/v1/agent/projects")
      .then((body) => {
        setProjects(body.projects)
        setProject((p) => p || body.projects.find((x) => x.current)?.id || body.projects[0]?.id || "")
      })
      .catch(() => undefined)
  }, [])
  const fetchConversation = () => serverJson<ConversationExport>(`/api/v1/agent/activity/conversation?id=${encodeURIComponent(id)}`)
  const run = async (what: "export" | "save") => {
    setBusy(true)
    setError(null)
    setMessage(null)
    try {
      const conv = await fetchConversation()
      if (what === "export") {
        const url = URL.createObjectURL(new Blob([conv.markdown], { type: "text/markdown" }))
        const a = document.createElement("a")
        a.href = url
        a.download = `conversation-${syncTable(id)}.md`
        a.click()
        URL.revokeObjectURL(url)
        setMessage(`Exported ${conv.turns.length} messages.`)
      } else {
        const out = await serverJson<{ summary: Record<string, number> }>(`/api/v1/agent/projects/${encodeURIComponent(project)}/sync/conversations`, {
          method: "POST",
          body: JSON.stringify(saveRequest(conv)),
        })
        const name = projects.find((p) => p.id === project)?.name ?? project
        const s = out.summary ?? {}
        setMessage(
          s.unchanged
            ? `Already saved in ${name}, unchanged.`
            : `Saved ${conv.turns.length} messages to ${name} as a source; the wiki is being updated so chat can answer from it.`,
        )
      }
      if (conv.source === "activity") setMessage((m) => `${m ?? ""} Only the activity log's shortened text was available.`)
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="rounded-md border p-2 text-sm">
      <div className="mb-1 font-medium">
        Conversation <span className="font-mono text-xs">{id}</span>
      </div>
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" variant="outline" type="button" disabled={busy} onClick={() => void run("export")}>
          <Download className="mr-1 h-3.5 w-3.5" />
          Export
        </Button>
        <select aria-label="Project to save to" className="h-8 rounded-md border bg-background px-2" value={project} onChange={(e) => setProject(e.target.value)}>
          {projects.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </select>
        <Button size="sm" variant="outline" type="button" disabled={busy || !project} onClick={() => void run("save")}>
          <BookPlus className="mr-1 h-3.5 w-3.5" />
          Save to wiki
        </Button>
      </div>
      {message && <p className="mt-1 text-xs text-muted-foreground">{message}</p>}
      {error && <p className="mt-1 text-xs text-destructive">{error}</p>}
    </div>
  )
}

/** Conversations in the list, in order of their latest call, with counts. */
export interface ConversationSummary {
  id: string
  key: "conversationId" | "sessionId"
  userId: string
  agentId: string
  calls: number
  last: string
}

export function conversations(items: ActivityItem[]): ConversationSummary[] {
  const out = new Map<string, ConversationSummary>()
  for (const item of items) {
    const key = item.conversationId ? "conversationId" : "sessionId"
    const id = item.conversationId || item.sessionId
    if (!id) continue
    const seen = out.get(`${key}:${id}`)
    if (seen) seen.calls += 1
    else out.set(`${key}:${id}`, { id, key, userId: item.userId, agentId: item.agentId, calls: 1, last: item.at })
  }
  return [...out.values()]
}

function when(iso: string) {
  const d = new Date(iso.replace(" ", "T").replace(/\+00$/, "Z"))
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString()
}

function errorText(err: unknown) {
  return err instanceof Error ? err.message : String(err)
}

function Chip({ label, value, onPick }: { label: string; value: string; onPick: () => void }) {
  if (!value) return null
  return (
    <button type="button" onClick={onPick} className="rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] hover:bg-accent" title={`Show only ${label} ${value}`}>
      {label} {value}
    </button>
  )
}

function MemoryList({ title, items }: { title: string; items?: ActivityMemory[] }) {
  if (!items?.length) return null
  return (
    <div>
      <div className="mb-1 text-xs font-medium text-muted-foreground">{title}</div>
      <ul className="space-y-1">
        {items.map((m) => (
          <li key={`${title}-${m.id}`} className="text-xs">
            <span className="font-mono text-muted-foreground">#{m.id}</span>
            {m.event && <span className="ml-1 rounded bg-muted px-1">{m.event}</span>}
            {m.kind && <span className={`ml-1 rounded px-1 ${m.kind === "commitment" ? "bg-amber-100 text-amber-900 dark:bg-amber-900/40 dark:text-amber-200" : "bg-muted"}`}>{m.kind}</span>}
            <span className="ml-1">{m.text}</span>
          </li>
        ))}
      </ul>
    </div>
  )
}

export function AgentActivityTab() {
  const [filter, setFilter] = useState<ActivityFilter>({})
  const [draft, setDraft] = useState<ActivityFilter>({})
  const [items, setItems] = useState<ActivityItem[] | null>(null)
  const [next, setNext] = useState<number | null>(null)
  const [scope, setScope] = useState("")
  const [open, setOpen] = useState<Record<number, boolean>>({})
  const [people, setPeople] = useState<Person[]>([])
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)

  const load = useCallback(
    async (before?: number) => {
      setBusy(true)
      setError(null)
      try {
        const body = await serverJson<{ activity: ActivityItem[]; next: number | null; scope: string }>(`/api/v1/agent/activity?${activityQuery(filter, before)}`)
        setItems((prev) => (before && prev ? [...prev, ...body.activity] : body.activity))
        setNext(body.next ?? null)
        setScope(body.scope)
      } catch (err) {
        setError(errorText(err))
        if (!before) setItems([])
      } finally {
        setBusy(false)
      }
    },
    [filter],
  )

  useEffect(() => {
    void load()
  }, [load])

  useEffect(() => {
    serverJson<{ people: Person[] }>("/api/v1/admin/people")
      .then((body) => setPeople(body.people))
      .catch(() => undefined)
  }, [])

  const pick = (key: keyof ActivityFilter, value: string) => {
    const nextFilter = { ...filter, [key]: value }
    setDraft(nextFilter)
    setFilter(nextFilter)
  }
  const active = Object.entries(filter).filter(([, v]) => v)
  const convs = useMemo(() => conversations(items ?? []), [items])

  return (
    <div className="space-y-3">
      <p className="text-sm text-muted-foreground">
        What agents did with memory: every remember, capture, context, search and answer call, with the end user, agent, conversation and session, and the
        memories written or served. {scope === "organisation" ? "You see your whole organisation." : scope ? "You see what your own keys did." : ""} Agents send
        <code className="mx-1">sessionId</code>and<code className="mx-1">conversationId</code>with their calls to group them here.
      </p>
      <form
        className="flex flex-wrap items-end gap-2 text-sm"
        onSubmit={(e) => {
          e.preventDefault()
          setFilter(draft)
        }}
      >
        {FILTER_FIELDS.map((f) => (
          <label key={f.key} className="flex flex-col gap-0.5">
            <span className="text-xs text-muted-foreground">{f.label}</span>
            <Input className="h-8 w-40" value={draft[f.key] ?? ""} onChange={(e) => setDraft({ ...draft, [f.key]: e.target.value })} placeholder="any" />
          </label>
        ))}
        <label className="flex flex-col gap-0.5">
          <span className="text-xs text-muted-foreground">Action</span>
          <select className="h-8 rounded-md border bg-background px-2" value={draft.action ?? ""} onChange={(e) => setDraft({ ...draft, action: e.target.value })}>
            <option value="">any</option>
            {ACTIONS.map((a) => (
              <option key={a} value={a}>
                {a}
              </option>
            ))}
          </select>
        </label>
        <Button size="sm" type="submit">
          Apply
        </Button>
        <Button size="sm" variant="ghost" type="button" onClick={() => void load()} aria-label="Refresh" disabled={busy}>
          <RefreshCw className="mr-1 h-3.5 w-3.5" />
          Refresh
        </Button>
      </form>
      {active.length > 0 && (
        <div className="flex flex-wrap items-center gap-1 text-xs">
          {active.map(([k, v]) => (
            <button
              key={k}
              type="button"
              className="inline-flex items-center gap-1 rounded-full border px-2 py-0.5 hover:bg-accent"
              onClick={() => {
                const { [k as keyof ActivityFilter]: _, ...rest } = filter
                setDraft(rest)
                setFilter(rest)
              }}
            >
              {k} = {v} <X className="h-3 w-3" />
            </button>
          ))}
        </div>
      )}
      {error && <p className="text-sm text-destructive">{error}</p>}
      {scope === "organisation" && (
        <ClearMemory
          items={items ?? []}
          filter={filter}
          onCleared={(message) => {
            setNotice(message)
            void load()
          }}
        />
      )}
      {notice && <p className="text-sm text-muted-foreground">{notice}</p>}
      {(filter.conversationId || filter.sessionId) && <ConversationActions key={filter.conversationId || filter.sessionId} id={(filter.conversationId || filter.sessionId)!} />}
      {convs.length > 0 && !filter.conversationId && (
        <div className="rounded-md border p-2 text-xs">
          <div className="mb-1 font-medium">Conversations in view</div>
          <div className="flex flex-wrap gap-1">
            {convs.slice(0, 12).map((c) => (
              <button key={`${c.key}:${c.id}`} type="button" className="rounded border px-2 py-0.5 hover:bg-accent" onClick={() => pick(c.key, c.id)}>
                {c.userId || "?"} · {c.agentId || "agent"} · {c.calls} call(s)
              </button>
            ))}
          </div>
        </div>
      )}
      {items && items.length === 0 && !error && <p className="text-sm text-muted-foreground">No agent activity yet{active.length ? " for this filter" : ""}.</p>}
      <ul className="divide-y rounded-md border">
        {(items ?? []).map((item) => {
          const expanded = !!open[item.id]
          const failed = item.status >= 400
          return (
            <li key={item.id} className="p-2 text-sm">
              <button type="button" className="flex w-full items-start gap-2 text-left" onClick={() => setOpen({ ...open, [item.id]: !expanded })}>
                {expanded ? <ChevronDown className="mt-0.5 h-4 w-4 shrink-0" /> : <ChevronRight className="mt-0.5 h-4 w-4 shrink-0" />}
                <span className="w-36 shrink-0 text-xs text-muted-foreground">{when(item.at)}</span>
                <span className={`shrink-0 rounded px-1.5 text-xs font-medium ${failed ? "bg-destructive/15 text-destructive" : "bg-primary/10"}`}>{item.action}</span>
                <span className="min-w-0 flex-1 truncate">
                  {item.query && <span className="text-muted-foreground">“{item.query}” </span>}
                  {summary(item)}
                </span>
                <span className="shrink-0 text-xs text-muted-foreground">
                  {item.status} · {item.latencyMs} ms
                </span>
              </button>
              <div className="ml-6 mt-1 flex flex-wrap gap-1">
                <Chip label="user" value={item.userId} onPick={() => pick("userId", item.userId)} />
                <Chip label="agent" value={item.agentId} onPick={() => pick("agentId", item.agentId)} />
                <Chip label="conversation" value={item.conversationId} onPick={() => pick("conversationId", item.conversationId)} />
                <Chip label="session" value={item.sessionId} onPick={() => pick("sessionId", item.sessionId)} />
                {item.runId && <span className="rounded bg-muted px-1.5 py-0.5 font-mono text-[11px]">run {item.runId}</span>}
              </div>
              {expanded && (
                <div className="ml-6 mt-2 space-y-2 rounded-md bg-muted/40 p-2">
                  {item.detail.said && (
                    <p className="text-xs">
                      <span className="font-medium">User:</span> {item.detail.said}
                    </p>
                  )}
                  {item.detail.reply && (
                    <p className="text-xs">
                      <span className="font-medium">Agent:</span> {item.detail.reply}
                    </p>
                  )}
                  {item.detail.answer && <p className="text-xs">{item.detail.answer}</p>}
                  <MemoryList title={item.detail.extraction ? `Extracted (${item.detail.extraction})` : "Written"} items={item.detail.written} />
                  <MemoryList title="Served to the agent" items={item.detail.served} />
                  <p className="text-[11px] text-muted-foreground">
                    Key {item.keyId || "web session"} ({item.keyKind}) of {proposer(item.ownerId, people)} · project {item.projectId || "–"}
                    {item.eventId && ` · event ${item.eventId}`} · activity #{item.id}
                  </p>
                </div>
              )}
            </li>
          )
        })}
      </ul>
      {next && (
        <Button size="sm" variant="outline" onClick={() => void load(next)} disabled={busy}>
          Load more
        </Button>
      )}
    </div>
  )
}
