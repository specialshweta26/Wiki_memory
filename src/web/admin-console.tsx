import { useCallback, useEffect, useState } from "react"
import { Activity as ActivityIcon, BarChart3, Bot, BrainCircuit, Copy, KeyRound, Mail, MessageSquareWarning, Users, X } from "lucide-react"
import { invoke } from "@tauri-apps/api/core"
import type { ServerProject } from "@/web/projects-home"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { serverJson } from "@/web/shims/server"
import { OrgProposalsTab } from "@/web/org-proposals"
import { AgentActivityTab } from "@/web/agent-activity"

/**
 * Organization administration for the hosted app (admins only): people,
 * invitations, activity (audit log), usage, rated answers, and organisation
 * memory review (org-proposals.tsx). See server/admin.rs.
 */

interface PersonRow {
  id: string
  email: string
  name: string
  role: "admin" | "member"
  disabled: boolean
  createdAt: string
  lastSeenAt?: string | null
  projectsOwned: number
}

interface Invite {
  id?: string
  email: string
  role: string
  createdAt: string
  expiresAt: string
  invitedBy?: string | null
}

export interface ActivityItem {
  id: number
  at: string
  action: string
  target: string
  detail: Record<string, unknown> | null
  projectId?: string | null
  projectName?: string | null
  user?: { id: string; email?: string | null; name?: string | null } | null
}

type Tab = "people" | "invites" | "activity" | "usage" | "answers" | "orgmemory" | "agents"

function errorText(err: unknown) {
  return err instanceof Error ? err.message : String(err)
}

export function timeAgo(iso?: string | null) {
  if (!iso) return "never"
  const ms = Date.now() - new Date(iso).getTime()
  if (Number.isNaN(ms)) return ""
  const min = Math.round(ms / 60000)
  if (min < 1) return "just now"
  if (min < 60) return `${min} min ago`
  const h = Math.round(min / 60)
  if (h < 24) return `${h} h ago`
  const d = Math.round(h / 24)
  return d < 30 ? `${d} d ago` : new Date(iso).toLocaleDateString()
}

const ACTION_TEXT: Record<string, string> = {
  signed_in: "signed in",
  "project.created": "created project",
  "project.updated": "changed project",
  "project.archived": "archived project",
  "member.added": "shared with",
  "member.role": "changed a role in",
  "member.removed": "removed someone from",
  "member.left": "left",
  "file.uploaded": "uploaded",
  "import.queued": "queued for import",
  "import.done": "imported",
  "import.failed": "import failed:",
  "import.cancelled": "cancelled import of",
  "page.edited": "edited page",
  "invite.created": "invited",
  "invite.accepted": "joined as",
  "person.role": "changed the role of",
  "person.deactivated": "deactivated",
  "person.reactivated": "reactivated",
  "person.password_reset": "reset the password of",
  "apikey.created": "created an API key",
}

/** One line of activity: who, what, on what, when. */
export function ActivityLine({ item, showProject }: { item: ActivityItem; showProject?: boolean }) {
  const who = item.user?.name || item.user?.email || "Someone"
  const what = ACTION_TEXT[item.action] ?? item.action
  const pages = typeof item.detail?.pages === "number" ? ` (${item.detail.pages} pages)` : ""
  const err = item.action === "import.failed" && typeof item.detail?.error === "string" ? ` — ${String(item.detail.error).slice(0, 120)}` : ""
  return (
    <li className="flex gap-3 px-3 py-2 text-sm">
      <span className="w-20 shrink-0 text-xs text-muted-foreground" title={new Date(item.at).toLocaleString()}>{timeAgo(item.at)}</span>
      <span className="min-w-0 flex-1">
        <span className="font-medium">{who}</span> {what} <span className="font-medium">{item.target}</span>
        {pages}
        {showProject && item.projectName && <span className="text-muted-foreground"> · {item.projectName}</span>}
        {err && <span className="text-destructive">{err}</span>}
      </span>
    </li>
  )
}

export function AdminConsole({ onClose, selfId }: { onClose: () => void; selfId: string }) {
  const [tab, setTab] = useState<Tab>("people")
  const tabs: Array<{ id: Tab; label: string; icon: typeof Users }> = [
    { id: "people", label: "People", icon: Users },
    { id: "invites", label: "Invitations", icon: Mail },
    { id: "activity", label: "Activity", icon: ActivityIcon },
    { id: "usage", label: "Usage", icon: BarChart3 },
    { id: "answers", label: "Answers", icon: MessageSquareWarning },
    { id: "orgmemory", label: "Organisation memory", icon: BrainCircuit },
    { id: "agents", label: "Agent activity", icon: Bot },
  ]
  return (
    <div className="fixed inset-0 z-[60] flex bg-background/95 text-foreground backdrop-blur-sm">
      <div className="mx-auto flex h-full w-full max-w-5xl flex-col px-4 py-6 sm:px-6">
        <div className="mb-4 flex items-center justify-between gap-3">
          <h1 className="text-xl font-semibold">Admin console</h1>
          <button type="button" onClick={onClose} className="rounded p-1.5 hover:bg-accent" aria-label="Close admin console">
            <X className="h-5 w-5" />
          </button>
        </div>
        <div className="mb-4 flex flex-wrap gap-1 border-b pb-2">
          {tabs.map((t) => (
            <button
              key={t.id}
              type="button"
              onClick={() => setTab(t.id)}
              className={`inline-flex items-center gap-1.5 rounded-md px-3 py-1.5 text-sm ${tab === t.id ? "bg-primary text-primary-foreground" : "hover:bg-accent"}`}
            >
              <t.icon className="h-4 w-4" />
              {t.label}
            </button>
          ))}
        </div>
        <div className="min-h-0 flex-1 overflow-auto">
          {tab === "people" && <PeopleTab selfId={selfId} />}
          {tab === "invites" && <InvitesTab />}
          {tab === "activity" && <AuditTab />}
          {tab === "usage" && <UsageTab />}
          {tab === "answers" && <AnswersTab />}
          {tab === "orgmemory" && <OrgProposalsTab />}
          {tab === "agents" && <AgentActivityTab />}
        </div>
      </div>
    </div>
  )
}

function PeopleTab({ selfId }: { selfId: string }) {
  const [people, setPeople] = useState<PersonRow[]>([])
  const [error, setError] = useState<string | null>(null)
  const [resetting, setResetting] = useState<PersonRow | null>(null)
  const [password, setPassword] = useState("")
  const load = useCallback(async () => {
    try {
      setPeople((await serverJson<{ people: PersonRow[] }>("/api/v1/admin/people")).people)
    } catch (err) {
      setError(errorText(err))
    }
  }, [])
  useEffect(() => {
    void load()
  }, [load])
  const change = async (id: string, body: Record<string, unknown>) => {
    setError(null)
    try {
      await serverJson(`/api/v1/admin/people/${encodeURIComponent(id)}`, { method: "PATCH", body: JSON.stringify(body) })
      await load()
    } catch (err) {
      setError(errorText(err))
    }
  }
  return (
    <div className="space-y-3">
      {error && <p className="rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-sm text-destructive">{error}</p>}
      <div className="overflow-x-auto rounded-md border">
        <table className="w-full min-w-[640px] text-sm">
          <thead className="bg-muted/50 text-left text-xs text-muted-foreground">
            <tr>
              <th className="px-3 py-2 font-medium">Person</th>
              <th className="px-3 py-2 font-medium">Role</th>
              <th className="px-3 py-2 font-medium">Last active</th>
              <th className="px-3 py-2 font-medium">Projects</th>
              <th className="px-3 py-2" />
            </tr>
          </thead>
          <tbody className="divide-y">
            {people.map((p) => (
              <tr key={p.id} className={p.disabled ? "opacity-50" : ""}>
                <td className="px-3 py-2">
                  <div className="font-medium">{p.name || p.email}{p.id === selfId && <span className="ml-1 text-xs text-muted-foreground">(you)</span>}</div>
                  <div className="text-xs text-muted-foreground">{p.email}{p.disabled && " · deactivated"}</div>
                </td>
                <td className="px-3 py-2">
                  <select
                    className="h-8 rounded-md border bg-background px-2 text-xs"
                    value={p.role}
                    disabled={p.id === selfId}
                    onChange={(e) => void change(p.id, { role: e.target.value })}
                  >
                    <option value="member">Member</option>
                    <option value="admin">Admin</option>
                  </select>
                </td>
                <td className="px-3 py-2 text-xs text-muted-foreground">{timeAgo(p.lastSeenAt)}</td>
                <td className="px-3 py-2 text-xs">{p.projectsOwned}</td>
                <td className="px-3 py-2 text-right">
                  {p.id !== selfId && (
                    <div className="flex justify-end gap-1">
                      <Button size="sm" variant="ghost" className="h-7 px-2 text-xs" onClick={() => { setResetting(p); setPassword("") }}>
                        <KeyRound className="mr-1 h-3.5 w-3.5" />
                        Reset password
                      </Button>
                      <Button size="sm" variant="ghost" className="h-7 px-2 text-xs" onClick={() => void change(p.id, { disabled: !p.disabled })}>
                        {p.disabled ? "Reactivate" : "Deactivate"}
                      </Button>
                    </div>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {resetting && (
        <form
          className="flex flex-wrap items-center gap-2 rounded-md border p-3 text-sm"
          onSubmit={async (e) => {
            e.preventDefault()
            setError(null)
            try {
              await serverJson(`/api/v1/admin/people/${encodeURIComponent(resetting.id)}/password`, { method: "POST", body: JSON.stringify({ password }) })
              setResetting(null)
            } catch (err) {
              setError(errorText(err))
            }
          }}
        >
          <span>New password for {resetting.email}:</span>
          <Input className="h-8 w-56" type="password" autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} minLength={10} required />
          <Button size="sm" type="submit">Set password</Button>
          <Button size="sm" type="button" variant="outline" onClick={() => setResetting(null)}>Cancel</Button>
          <span className="w-full text-xs text-muted-foreground">At least 10 characters. They are signed out everywhere and use this password next.</span>
        </form>
      )}
    </div>
  )
}

function InvitesTab() {
  const [invites, setInvites] = useState<Invite[]>([])
  const [email, setEmail] = useState("")
  const [role, setRole] = useState<"member" | "admin">("member")
  const [link, setLink] = useState<{ email: string; url: string } | null>(null)
  const [copied, setCopied] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const load = useCallback(async () => {
    try {
      setInvites((await serverJson<{ invites: Invite[] }>("/api/v1/admin/invites")).invites)
    } catch (err) {
      setError(errorText(err))
    }
  }, [])
  useEffect(() => {
    void load()
  }, [load])
  return (
    <div className="space-y-4">
      <form
        className="flex flex-wrap gap-2"
        onSubmit={async (e) => {
          e.preventDefault()
          setError(null)
          setCopied(false)
          try {
            const body = await serverJson<{ link: string; invite: Invite }>("/api/v1/admin/invites", { method: "POST", body: JSON.stringify({ email, role }) })
            setLink({ email: body.invite.email, url: body.link })
            setEmail("")
            await load()
          } catch (err) {
            setError(errorText(err))
          }
        }}
      >
        <Input className="min-w-0 flex-1" type="email" placeholder="Email to invite" value={email} onChange={(e) => setEmail(e.target.value)} required />
        <select className="h-9 rounded-md border bg-background px-2 text-sm" value={role} onChange={(e) => setRole(e.target.value as "member" | "admin")}>
          <option value="member">Member</option>
          <option value="admin">Admin</option>
        </select>
        <Button type="submit">Create invite link</Button>
      </form>
      {error && <p className="text-sm text-destructive">{error}</p>}
      {link && (
        <div className="rounded-md border border-primary/40 bg-primary/5 p-3 text-sm">
          <div className="mb-1 font-medium">Invite link for {link.email}</div>
          <p className="mb-2 text-xs text-muted-foreground">Send this link to them yourself. It works once and expires in 14 days; it is not shown again.</p>
          <div className="flex gap-2">
            <Input readOnly value={link.url} className="font-mono text-xs" onFocus={(e) => e.currentTarget.select()} />
            <Button
              type="button"
              variant="outline"
              onClick={async () => {
                try {
                  await navigator.clipboard.writeText(link.url)
                  setCopied(true)
                } catch {
                  setCopied(false)
                }
              }}
            >
              <Copy className="mr-1 h-4 w-4" />
              {copied ? "Copied" : "Copy"}
            </Button>
          </div>
        </div>
      )}
      <div>
        <h2 className="mb-2 text-sm font-medium text-muted-foreground">Pending invitations</h2>
        {invites.length === 0 ? (
          <p className="text-sm text-muted-foreground">None.</p>
        ) : (
          <ul className="divide-y rounded-md border">
            {invites.map((i) => (
              <li key={i.id ?? i.email} className="flex flex-wrap items-center gap-2 px-3 py-2 text-sm">
                <span className="min-w-0 flex-1">
                  <span className="font-medium">{i.email}</span>
                  <span className="text-xs text-muted-foreground"> · {i.role} · expires {new Date(i.expiresAt).toLocaleDateString()}{i.invitedBy ? ` · by ${i.invitedBy}` : ""}</span>
                </span>
                <Button
                  size="sm"
                  variant="ghost"
                  className="h-7 text-xs"
                  onClick={async () => {
                    try {
                      await serverJson(`/api/v1/admin/invites/${encodeURIComponent(i.id ?? "")}`, { method: "DELETE" })
                      await load()
                    } catch (err) {
                      setError(errorText(err))
                    }
                  }}
                >
                  Revoke
                </Button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  )
}

function AuditTab() {
  const [items, setItems] = useState<ActivityItem[]>([])
  const [more, setMore] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const load = useCallback(async (before?: number) => {
    try {
      const url = `/api/v1/admin/audit${before ? `?before=${before}` : ""}`
      const body = await serverJson<{ activity: ActivityItem[] }>(url)
      setItems((prev) => (before ? [...prev, ...body.activity] : body.activity))
      setMore(body.activity.length === 100)
    } catch (err) {
      setError(errorText(err))
    }
  }, [])
  useEffect(() => {
    void load()
  }, [load])
  return (
    <div className="space-y-2">
      {error && <p className="text-sm text-destructive">{error}</p>}
      <ul className="divide-y rounded-md border">
        {items.map((item) => <ActivityLine key={item.id} item={item} showProject />)}
        {items.length === 0 && <li className="px-3 py-6 text-center text-sm text-muted-foreground">No activity yet.</li>}
      </ul>
      {more && items.length > 0 && (
        <Button variant="outline" size="sm" onClick={() => void load(items[items.length - 1].id)}>Load older</Button>
      )}
    </div>
  )
}

function UsageTab() {
  const [usage, setUsage] = useState<Record<string, number> | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    serverJson<{ usage: Record<string, number> }>("/api/v1/admin/usage")
      .then((b) => setUsage(b.usage))
      .catch((err) => setError(errorText(err)))
  }, [])
  const tiles: Array<[string, string]> = [
    ["people", "Active people"],
    ["activeLast30Days", "Signed in, last 30 days"],
    ["projects", "Projects"],
    ["importsLast30Days", "Imports, last 30 days"],
    ["failedImportsLast30Days", "Failed imports, last 30 days"],
    ["pendingInvites", "Pending invitations"],
  ]
  return (
    <div>
      {error && <p className="text-sm text-destructive">{error}</p>}
      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
        {tiles.map(([key, label]) => (
          <div key={key} className="rounded-lg border p-4">
            <div className="text-2xl font-semibold tabular-nums">{usage ? usage[key] ?? 0 : "—"}</div>
            <div className="text-xs text-muted-foreground">{label}</div>
          </div>
        ))}
      </div>
      <p className="mt-4 text-xs text-muted-foreground">Model API costs are billed by your model provider; check its dashboard for spend.</p>
    </div>
  )
}

interface FeedbackEntry {
  id: number
  userId: string
  question: string
  answer: string
  rating: number
  comment: string
  references: Array<{ kind: string; path: string; title: string }>
  createdAt: string
}

/** Rated chat answers for one project: what people disliked, and why. */
function AnswersTab() {
  const [projects, setProjects] = useState<ServerProject[]>([])
  const [projectPath, setProjectPath] = useState("")
  const [onlyBad, setOnlyBad] = useState(true)
  const [items, setItems] = useState<FeedbackEntry[]>([])
  const [error, setError] = useState<string | null>(null)

  useEffect(() => {
    serverJson<{ projects: ServerProject[] }>("/api/v1/projects")
      .then((body) => {
        setProjects(body.projects)
        setProjectPath((current) => current || body.projects[0]?.path || "")
      })
      .catch((err) => setError(err instanceof Error ? err.message : String(err)))
  }, [])

  useEffect(() => {
    if (!projectPath) return
    invoke<FeedbackEntry[]>("list_answer_feedback", { projectPath, limit: 200, onlyNegative: onlyBad })
      .then((list) => {
        setItems(list)
        setError(null)
      })
      .catch((err) => setError(err instanceof Error ? err.message : String(err)))
  }, [projectPath, onlyBad])

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center gap-3 text-sm">
        <select className="rounded-md border bg-background px-2 py-1.5" value={projectPath} onChange={(e) => setProjectPath(e.target.value)}>
          {projects.map((p) => (
            <option key={p.id} value={p.path}>
              {p.name}
            </option>
          ))}
        </select>
        <label className="inline-flex items-center gap-1.5">
          <input type="checkbox" checked={onlyBad} onChange={(e) => setOnlyBad(e.target.checked)} />
          Only answers rated 👎
        </label>
        <span className="text-muted-foreground">{items.length} answer(s)</span>
      </div>
      {error && <p className="text-sm text-destructive">{error}</p>}
      {items.length === 0 && !error && <p className="text-sm text-muted-foreground">No rated answers yet.</p>}
      <ul className="space-y-2">
        {items.map((item) => (
          <li key={item.id} className="rounded-md border p-3 text-sm">
            <div className="mb-1 flex items-center gap-2 text-xs text-muted-foreground">
              <span>{item.rating > 0 ? "👍" : "👎"}</span>
              <span>{timeAgo(item.createdAt)}</span>
            </div>
            <div className="font-medium">{item.question}</div>
            {item.comment && <div className="mt-1 text-destructive">“{item.comment}”</div>}
            <details className="mt-1">
              <summary className="cursor-pointer text-xs text-muted-foreground">Answer and sources</summary>
              <p className="mt-1 whitespace-pre-wrap text-xs">{item.answer}</p>
              <ul className="mt-1 list-disc pl-4 text-xs text-muted-foreground">
                {item.references.map((r, i) => (
                  <li key={i}>{r.title || r.path}</li>
                ))}
              </ul>
            </details>
          </li>
        ))}
      </ul>
    </div>
  )
}
