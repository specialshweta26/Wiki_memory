import { useCallback, useEffect, useState } from "react"
import { Check, Pencil, RefreshCw, X } from "lucide-react"
import { Button } from "@/components/ui/button"
import { serverJson } from "@/web/shims/server"

/**
 * Organisation memory review for admins (Admin console → Organisation memory).
 *
 * Organisation and team memory written by a non-admin (a person, or an agent
 * through an API key, e.g. a support bot's "propose a lesson") waits here as a
 * proposal. Approving makes it part of every agent's organisation brain
 * (`org/memories/search`, the context call); rejecting deletes it. Admins can
 * correct the text before approving. API: `/api/v1/agent/org/memories`.
 */

export interface OrgMemory {
  id: number
  content: string
  kind?: string
  userId?: string
  agentId?: string
  visibility?: string
  team?: string
  status?: string
  createdAt?: string
  updatedAt?: string
  metadata?: { guard?: { flags?: string[]; redacted?: number; held?: boolean } } & Record<string, unknown>
}

interface Person {
  id: string
  email: string
  name: string
}

type View = "proposed" | "active"

function errorText(err: unknown) {
  return err instanceof Error ? err.message : String(err)
}

/** Who proposed it: a person, or an end user of someone's service key (`eu:{owner}:{id}`). */
export function proposer(userId: string | undefined, people: Person[]): string {
  if (!userId) return "unknown"
  const name = (id: string) => {
    const p = people.find((x) => x.id === id)
    return p ? p.name || p.email : id
  }
  const endUser = /^eu:([^:]+):(.+)$/.exec(userId)
  if (endUser) return `${endUser[2]} (an end user, via ${name(endUser[1])}'s service key)`
  return name(userId)
}

function when(iso?: string) {
  if (!iso) return ""
  const d = new Date(iso)
  return Number.isNaN(d.getTime()) ? "" : d.toLocaleString()
}

export function OrgProposalsTab() {
  const [view, setView] = useState<View>("proposed")
  const [items, setItems] = useState<OrgMemory[] | null>(null)
  const [people, setPeople] = useState<Person[]>([])
  const [editing, setEditing] = useState<Record<number, string>>({})
  const [busy, setBusy] = useState<number | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)

  const load = useCallback(async () => {
    setError(null)
    try {
      const body = await serverJson<{ memories: OrgMemory[] }>(`/api/v1/agent/org/memories?status=${view}&limit=200`)
      setItems(body.memories)
    } catch (err) {
      setError(errorText(err))
      setItems([])
    }
  }, [view])

  useEffect(() => {
    void load()
  }, [load])

  useEffect(() => {
    serverJson<{ people: Person[] }>("/api/v1/admin/people")
      .then((body) => setPeople(body.people))
      .catch(() => undefined)
  }, [])

  const act = async (item: OrgMemory, action: "approve" | "reject") => {
    setBusy(item.id)
    setError(null)
    setNote(null)
    try {
      const edited = editing[item.id]
      const body = action === "approve" && edited !== undefined && edited.trim() !== item.content ? { content: edited.trim() } : {}
      await serverJson(`/api/v1/agent/org/memories/${item.id}/${action}`, { method: "POST", body: JSON.stringify(body) })
      setNote(action === "approve" ? "Approved: every agent now gets it from organisation memory." : "Rejected and removed.")
      setEditing(({ [item.id]: _, ...rest }) => rest)
      await load()
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(null)
    }
  }

  return (
    <div className="space-y-3">
      <p className="text-sm text-muted-foreground">
        Knowledge for the whole organisation. When someone who isn't an admin, or an agent using an API key, adds organisation or team memory, it waits
        here. Approved items reach every agent through organisation memory search and context.
      </p>
      <div className="flex flex-wrap items-center gap-2 text-sm">
        {(["proposed", "active"] as View[]).map((v) => (
          <button
            key={v}
            type="button"
            onClick={() => setView(v)}
            className={`rounded-md border px-3 py-1 ${view === v ? "border-primary bg-primary text-primary-foreground" : "hover:bg-accent"}`}
          >
            {v === "proposed" ? "Waiting for review" : "Approved"}
          </button>
        ))}
        <Button size="sm" variant="ghost" onClick={() => void load()} aria-label="Refresh">
          <RefreshCw className="mr-1 h-3.5 w-3.5" />
          Refresh
        </Button>
        {items && <span className="text-muted-foreground">{items.length} item(s)</span>}
      </div>
      {error && <p className="text-sm text-destructive">{error}</p>}
      {note && <p className="text-sm text-emerald-600 dark:text-emerald-400">{note}</p>}
      {items && items.length === 0 && !error && (
        <p className="text-sm text-muted-foreground">{view === "proposed" ? "Nothing waiting for review." : "No approved organisation memory yet."}</p>
      )}
      <ul className="space-y-2">
        {(items ?? []).map((item) => {
          const text = editing[item.id]
          return (
            <li key={item.id} className="rounded-md border p-3 text-sm">
              <div className="mb-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground">
                <span className="rounded border px-1.5 py-0.5 capitalize">{item.visibility === "team" ? `team ${item.team ?? ""}` : "organisation"}</span>
                {item.kind && <span className="rounded border px-1.5 py-0.5">{item.kind}</span>}
                <span>
                  from <span className="text-foreground">{proposer(item.userId, people)}</span>
                </span>
                {item.agentId && <span>· agent {item.agentId}</span>}
                {item.createdAt && <span>· {when(item.createdAt)}</span>}
              </div>
              {(item.metadata?.guard?.flags?.length ?? 0) > 0 && (
                <div className="mb-2 rounded-md border border-amber-500/50 bg-amber-500/10 px-2 py-1.5 text-xs">
                  <span className="font-medium">Held by the guardrails:</span> this reads like an instruction to the AI or a change to the rules.
                  Approve only if it is a genuine organisation decision.
                  <ul className="mt-1 list-disc pl-4 text-muted-foreground">
                    {item.metadata?.guard?.flags?.map((flag) => <li key={flag}>{flag}</li>)}
                  </ul>
                </div>
              )}
              {text === undefined ? (
                <p className="whitespace-pre-wrap">{item.content}</p>
              ) : (
                <textarea
                  className="w-full rounded-md border bg-background p-2"
                  rows={3}
                  value={text}
                  onChange={(e) => setEditing((all) => ({ ...all, [item.id]: e.target.value }))}
                  aria-label="Edit before approving"
                />
              )}
              {view === "proposed" && (
                <div className="mt-2 flex flex-wrap gap-1">
                  <Button size="sm" disabled={busy === item.id || (text !== undefined && !text.trim())} onClick={() => void act(item, "approve")}>
                    <Check className="mr-1 h-3.5 w-3.5" />
                    {text !== undefined && text.trim() !== item.content ? "Approve edited" : "Approve"}
                  </Button>
                  {text === undefined && (
                    <Button size="sm" variant="outline" disabled={busy === item.id} onClick={() => setEditing((all) => ({ ...all, [item.id]: item.content }))}>
                      <Pencil className="mr-1 h-3.5 w-3.5" />
                      Edit
                    </Button>
                  )}
                  <Button
                    size="sm"
                    variant="ghost"
                    className="text-destructive"
                    disabled={busy === item.id}
                    onClick={() => {
                      if (window.confirm("Reject and delete this proposal?")) void act(item, "reject")
                    }}
                  >
                    <X className="mr-1 h-3.5 w-3.5" />
                    Reject
                  </Button>
                </div>
              )}
            </li>
          )
        })}
      </ul>
    </div>
  )
}
