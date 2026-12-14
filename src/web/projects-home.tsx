import { useCallback, useEffect, useMemo, useState } from "react"
import { Activity as ActivityIcon, Archive, Building2, Check, Copy, FolderClosed, Lock, Plus, Settings2, Share2, Trash2, Users } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { serverJson } from "@/web/shims/server"
import { ActivityLine, type ActivityItem } from "@/web/admin-console"
import type { WikiProject } from "@/types/wiki"

/**
 * Projects home for the hosted web app (llm-wiki-server). People create,
 * share and open projects here; there are no folders to pick.
 * See plans/multi-user-collaboration.md.
 */

type Visibility = "private" | "shared" | "org"
type Role = "owner" | "editor" | "viewer"

export interface ServerProject {
  id: string
  name: string
  description: string
  visibility: Visibility
  owner: { id: string; email: string; name: string }
  role: Role
  members: number
  createdAt: string
  updatedAt: string
  path: string
  kind: "project" | "workspace"
}

/** The project's id, for API keys, agents and SDKs (`projectId` / `SOP_PROJECT_ID`), with a copy button. */
function ProjectId({ id }: { id: string }) {
  const [copied, setCopied] = useState(false)
  return (
    <button
      type="button"
      title="Copy the project id, for the API and agents"
      aria-label={`Copy project id ${id}`}
      className="mt-2 inline-flex max-w-full items-center gap-1 self-start rounded px-1 py-0.5 font-mono text-[10px] text-muted-foreground hover:bg-accent hover:text-foreground"
      onClick={async () => {
        await navigator.clipboard.writeText(id).catch(() => undefined)
        setCopied(true)
        setTimeout(() => setCopied(false), 1500)
      }}
    >
      <span className="font-sans">ID</span>
      <span className="truncate">{id}</span>
      {copied ? <Check className="h-3 w-3 shrink-0" /> : <Copy className="h-3 w-3 shrink-0" />}
    </button>
  )
}

interface Member {
  id: string
  email: string
  name: string
  role: Role
}

const VISIBILITY: Record<Visibility, { label: string; hint: string; icon: typeof Lock }> = {
  private: { label: "Private", hint: "Only you, and people you add", icon: Lock },
  shared: { label: "Specific people", hint: "Only the people you share it with", icon: Users },
  org: { label: "Whole organization", hint: "Everyone in your organization can read it", icon: Building2 },
}

function errorText(err: unknown) {
  return err instanceof Error ? err.message : String(err)
}

function when(iso: string) {
  if (!iso) return ""
  const date = new Date(iso)
  return Number.isNaN(date.getTime()) ? "" : date.toLocaleDateString(undefined, { day: "numeric", month: "short", year: "numeric" })
}

export function ProjectsHome({ onOpen }: { onOpen: (project: WikiProject) => void }) {
  const [projects, setProjects] = useState<ServerProject[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [creating, setCreating] = useState(false)
  const [sharing, setSharing] = useState<ServerProject | null>(null)
  const [editing, setEditing] = useState<ServerProject | null>(null)
  const [watching, setWatching] = useState<ServerProject | null>(null)

  const refresh = useCallback(async () => {
    try {
      const body = await serverJson<{ projects: ServerProject[] }>("/api/v1/projects")
      setProjects(body.projects)
      setError(null)
    } catch (err) {
      setError(errorText(err))
    }
  }, [])

  useEffect(() => {
    void refresh()
  }, [refresh])

  const groups = useMemo(() => {
    const list = projects ?? []
    return [
      { title: "My projects", items: list.filter((p) => p.kind === "project" && p.role === "owner") },
      { title: "Shared with me", items: list.filter((p) => p.kind === "project" && p.role !== "owner" && p.visibility !== "org") },
      { title: "Organization", items: list.filter((p) => p.kind === "project" && p.role !== "owner" && p.visibility === "org") },
      { title: "Workspaces", items: list.filter((p) => p.kind === "workspace") },
    ].filter((g) => g.items.length > 0)
  }, [projects])

  const open = (p: ServerProject) => onOpen({ id: p.id, name: p.name, path: p.path } as WikiProject)

  return (
    <div className="h-full overflow-auto bg-background text-foreground">
      <div className="mx-auto w-full max-w-5xl px-4 py-8 sm:px-6">
        <div className="mb-6 flex flex-wrap items-end justify-between gap-3">
          <div>
            <h1 className="text-2xl font-semibold">Projects</h1>
            <p className="text-sm text-muted-foreground">Knowledge bases you own, or that others shared with you.</p>
          </div>
          <Button onClick={() => setCreating(true)}>
            <Plus className="mr-2 h-4 w-4" />
            New project
          </Button>
        </div>
        {error && <p className="mb-4 rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-sm text-destructive">{error}</p>}
        {projects && projects.length === 0 && (
          <div className="rounded-lg border border-dashed p-10 text-center">
            <FolderClosed className="mx-auto mb-3 h-8 w-8 text-muted-foreground" />
            <p className="font-medium">No projects yet</p>
            <p className="mb-4 text-sm text-muted-foreground">Create one, then add documents to build its wiki.</p>
            <Button onClick={() => setCreating(true)}>New project</Button>
          </div>
        )}
        {groups.map((group) => (
          <section key={group.title} className="mb-8">
            <h2 className="mb-3 text-sm font-medium text-muted-foreground">{group.title}</h2>
            <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
              {group.items.map((p) => {
                const Vis = VISIBILITY[p.visibility]?.icon ?? Lock
                return (
                  <div key={p.id} className="group flex flex-col rounded-lg border bg-card p-4 transition-colors hover:border-primary/40">
                    <button type="button" className="flex-1 text-left" onClick={() => open(p)}>
                      <div className="flex items-start justify-between gap-2">
                        <div className="font-medium leading-snug">{p.name}</div>
                        <span className="shrink-0 rounded border px-1.5 py-0.5 text-[10px] capitalize text-muted-foreground">{p.role}</span>
                      </div>
                      {p.description && <p className="mt-1 line-clamp-2 text-xs text-muted-foreground">{p.description}</p>}
                      <div className="mt-3 flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
                        <span className="inline-flex items-center gap-1">
                          <Vis className="h-3 w-3" />
                          {VISIBILITY[p.visibility]?.label}
                        </span>
                        {p.kind === "project" && (
                          <span className="inline-flex items-center gap-1">
                            <Users className="h-3 w-3" />
                            {p.members}
                          </span>
                        )}
                        {p.owner.email && p.role !== "owner" && <span>by {p.owner.name || p.owner.email}</span>}
                        {when(p.updatedAt) && <span>{when(p.updatedAt)}</span>}
                      </div>
                    </button>
                    <ProjectId id={p.id} />
                    {p.kind === "project" && (
                      <div className="mt-3 flex gap-1 border-t pt-2">
                        <Button size="sm" variant="ghost" className="h-7 px-2 text-xs" onClick={() => setSharing(p)}>
                          <Share2 className="mr-1 h-3.5 w-3.5" />
                          {p.role === "owner" ? "Share" : "People"}
                        </Button>
                        <Button size="sm" variant="ghost" className="h-7 px-2 text-xs" onClick={() => setWatching(p)}>
                          <ActivityIcon className="mr-1 h-3.5 w-3.5" />
                          Activity
                        </Button>
                        {p.role === "owner" && (
                          <Button size="sm" variant="ghost" className="h-7 px-2 text-xs" onClick={() => setEditing(p)}>
                            <Settings2 className="mr-1 h-3.5 w-3.5" />
                            Settings
                          </Button>
                        )}
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          </section>
        ))}
      </div>
      <NewProjectDialog
        open={creating}
        onClose={() => setCreating(false)}
        onCreated={(p) => {
          setCreating(false)
          void refresh()
          open(p)
        }}
      />
      {sharing && <ShareDialog project={sharing} onClose={() => { setSharing(null); void refresh() }} />}
      {editing && <SettingsDialog project={editing} onClose={() => { setEditing(null); void refresh() }} />}
      {watching && <ActivityDialog project={watching} onClose={() => setWatching(null)} />}
    </div>
  )
}

function VisibilityChoice({ value, onChange }: { value: Visibility; onChange: (v: Visibility) => void }) {
  return (
    <div className="space-y-1.5">
      {(Object.keys(VISIBILITY) as Visibility[]).map((key) => {
        const Icon = VISIBILITY[key].icon
        return (
          <label key={key} className={`flex cursor-pointer items-start gap-2 rounded-md border px-3 py-2 text-sm ${value === key ? "border-primary bg-primary/5" : ""}`}>
            <input type="radio" name="visibility" className="mt-1" checked={value === key} onChange={() => onChange(key)} />
            <Icon className="mt-0.5 h-4 w-4 text-muted-foreground" />
            <span>
              <span className="block font-medium">{VISIBILITY[key].label}</span>
              <span className="block text-xs text-muted-foreground">{VISIBILITY[key].hint}</span>
            </span>
          </label>
        )
      })}
    </div>
  )
}

function NewProjectDialog({ open, onClose, onCreated }: { open: boolean; onClose: () => void; onCreated: (p: ServerProject) => void }) {
  const [name, setName] = useState("")
  const [description, setDescription] = useState("")
  const [visibility, setVisibility] = useState<Visibility>("private")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    if (open) {
      setName("")
      setDescription("")
      setVisibility("private")
      setError(null)
    }
  }, [open])
  return (
    <Dialog open={open} onOpenChange={(o) => !o && onClose()}>
      <DialogContent>
        <form
          onSubmit={async (e) => {
            e.preventDefault()
            setBusy(true)
            setError(null)
            try {
              const body = await serverJson<{ project: ServerProject }>("/api/v1/projects", {
                method: "POST",
                body: JSON.stringify({ name, description, visibility }),
              })
              onCreated(body.project)
            } catch (err) {
              setError(errorText(err))
            } finally {
              setBusy(false)
            }
          }}
          className="space-y-4"
        >
          <DialogHeader>
            <DialogTitle>New project</DialogTitle>
            <DialogDescription>A knowledge base: add documents and the wiki is built from them.</DialogDescription>
          </DialogHeader>
          <div className="space-y-1.5">
            <Label htmlFor="project-name">Name</Label>
            <Input id="project-name" value={name} onChange={(e) => setName(e.target.value)} placeholder="e.g. Q4 pricing research" autoFocus required />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="project-description">Description (optional)</Label>
            <Input id="project-description" value={description} onChange={(e) => setDescription(e.target.value)} placeholder="What it is for" />
          </div>
          <div className="space-y-1.5">
            <Label>Who can see it</Label>
            <VisibilityChoice value={visibility} onChange={setVisibility} />
          </div>
          {error && <p className="text-sm text-destructive">{error}</p>}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={onClose}>Cancel</Button>
            <Button type="submit" disabled={busy || !name.trim()}>{busy ? "Creating…" : "Create project"}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  )
}

function ShareDialog({ project, onClose }: { project: ServerProject; onClose: () => void }) {
  const owner = project.role === "owner"
  const [members, setMembers] = useState<Member[]>([])
  const [people, setPeople] = useState<Array<{ email: string; name: string }>>([])
  const [email, setEmail] = useState("")
  const [role, setRole] = useState<"viewer" | "editor">("viewer")
  const [error, setError] = useState<string | null>(null)
  const base = `/api/v1/projects/${encodeURIComponent(project.id)}`

  const load = useCallback(async () => {
    try {
      const body = await serverJson<{ members: Member[] }>(`${base}/members`)
      setMembers(body.members)
    } catch (err) {
      setError(errorText(err))
    }
  }, [base])

  useEffect(() => {
    void load()
    if (owner) {
      serverJson<{ people: Array<{ email: string; name: string }> }>("/api/v1/org/people")
        .then((b) => setPeople(b.people))
        .catch(() => setPeople([]))
    }
  }, [load, owner])

  const act = async (action: () => Promise<unknown>) => {
    setError(null)
    try {
      await action()
      await load()
    } catch (err) {
      setError(errorText(err))
    }
  }

  const memberEmails = new Set(members.map((m) => m.email))
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{owner ? `Share “${project.name}”` : `People in “${project.name}”`}</DialogTitle>
          <DialogDescription>
            {VISIBILITY[project.visibility]?.hint}. Editors can add documents and change the wiki; viewers can read and ask questions.
          </DialogDescription>
        </DialogHeader>
        {owner && (
          <form
            className="flex flex-wrap gap-2"
            onSubmit={(e) => {
              e.preventDefault()
              void act(async () => {
                await serverJson(`${base}/members`, { method: "POST", body: JSON.stringify({ email, role }) })
                setEmail("")
              })
            }}
          >
            <Input
              className="min-w-0 flex-1"
              list="org-people"
              type="email"
              placeholder="Colleague's email"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              required
            />
            <datalist id="org-people">
              {people.filter((p) => !memberEmails.has(p.email)).map((p) => (
                <option key={p.email} value={p.email}>{p.name}</option>
              ))}
            </datalist>
            <select className="h-9 rounded-md border bg-background px-2 text-sm" value={role} onChange={(e) => setRole(e.target.value as "viewer" | "editor")}>
              <option value="viewer">Viewer</option>
              <option value="editor">Editor</option>
            </select>
            <Button type="submit" disabled={!email.trim()}>Add</Button>
          </form>
        )}
        {error && <p className="text-sm text-destructive">{error}</p>}
        <ul className="max-h-72 divide-y overflow-auto rounded-md border">
          {members.map((m) => (
            <li key={m.id} className="flex items-center gap-2 px-3 py-2 text-sm">
              <div className="min-w-0 flex-1">
                <div className="truncate font-medium">{m.name || m.email}</div>
                <div className="truncate text-xs text-muted-foreground">{m.email}</div>
              </div>
              {owner && m.role !== "owner" ? (
                <>
                  <select
                    className="h-8 rounded-md border bg-background px-2 text-xs"
                    value={m.role}
                    onChange={(e) => void act(() => serverJson(`${base}/members/${encodeURIComponent(m.id)}`, { method: "PATCH", body: JSON.stringify({ role: e.target.value }) }))}
                  >
                    <option value="viewer">Viewer</option>
                    <option value="editor">Editor</option>
                  </select>
                  <button
                    type="button"
                    className="rounded p-1 text-muted-foreground hover:bg-accent hover:text-destructive"
                    aria-label={`Remove ${m.email}`}
                    onClick={() => void act(() => serverJson(`${base}/members/${encodeURIComponent(m.id)}`, { method: "DELETE" }))}
                  >
                    <Trash2 className="h-4 w-4" />
                  </button>
                </>
              ) : (
                <span className="text-xs capitalize text-muted-foreground">{m.role}</span>
              )}
            </li>
          ))}
        </ul>
        <DialogFooter>
          <Button onClick={onClose}>Done</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function SettingsDialog({ project, onClose }: { project: ServerProject; onClose: () => void }) {
  const [name, setName] = useState(project.name)
  const [description, setDescription] = useState(project.description)
  const [visibility, setVisibility] = useState<Visibility>(project.visibility)
  const [confirmArchive, setConfirmArchive] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const base = `/api/v1/projects/${encodeURIComponent(project.id)}`
  const save = async () => {
    setError(null)
    try {
      await serverJson(base, { method: "PATCH", body: JSON.stringify({ name, description, visibility }) })
      onClose()
    } catch (err) {
      setError(errorText(err))
    }
  }
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Project settings</DialogTitle>
        </DialogHeader>
        <div className="space-y-1.5">
          <Label htmlFor="settings-name">Name</Label>
          <Input id="settings-name" value={name} onChange={(e) => setName(e.target.value)} />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="settings-description">Description</Label>
          <Input id="settings-description" value={description} onChange={(e) => setDescription(e.target.value)} />
        </div>
        <div className="space-y-1.5">
          <Label>Who can see it</Label>
          <VisibilityChoice value={visibility} onChange={setVisibility} />
        </div>
        {error && <p className="text-sm text-destructive">{error}</p>}
        <div className="rounded-md border border-destructive/30 p-3 text-sm">
          {confirmArchive ? (
            <div className="flex flex-wrap items-center gap-2">
              <span className="flex-1">Archive “{project.name}” for everyone? Its files are kept.</span>
              <Button
                variant="destructive"
                size="sm"
                onClick={async () => {
                  try {
                    await serverJson(base, { method: "DELETE" })
                    onClose()
                  } catch (err) {
                    setError(errorText(err))
                  }
                }}
              >
                Archive
              </Button>
              <Button variant="outline" size="sm" onClick={() => setConfirmArchive(false)}>Cancel</Button>
            </div>
          ) : (
            <button type="button" className="inline-flex items-center gap-1 text-destructive" onClick={() => setConfirmArchive(true)}>
              <Archive className="h-4 w-4" />
              Archive project
            </button>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>Cancel</Button>
          <Button onClick={save} disabled={!name.trim()}>Save</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function ActivityDialog({ project, onClose }: { project: ServerProject; onClose: () => void }) {
  const [items, setItems] = useState<ActivityItem[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  useEffect(() => {
    serverJson<{ activity: ActivityItem[] }>(`/api/v1/projects/${encodeURIComponent(project.id)}/activity`)
      .then((b) => setItems(b.activity))
      .catch((err) => setError(errorText(err)))
  }, [project.id])
  return (
    <Dialog open onOpenChange={(o) => !o && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Activity in “{project.name}”</DialogTitle>
          <DialogDescription>Who added, imported, edited and shared what.</DialogDescription>
        </DialogHeader>
        {error && <p className="text-sm text-destructive">{error}</p>}
        <ul className="max-h-96 divide-y overflow-auto rounded-md border">
          {(items ?? []).map((item) => <ActivityLine key={item.id} item={item} />)}
          {items && items.length === 0 && <li className="px-3 py-6 text-center text-sm text-muted-foreground">Nothing yet.</li>}
        </ul>
        <DialogFooter>
          <Button onClick={onClose}>Close</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
