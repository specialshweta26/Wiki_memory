import { useCallback, useEffect, useState } from "react"
import { Copy, KeyRound, Trash2, X } from "lucide-react"
import { useTranslation } from "react-i18next"
import { Button } from "@/components/ui/button"
import { serverJson } from "@/web/shims/server"
import { timeAgo } from "@/web/admin-console"
import { ConnectClientsSection } from "@/web/connect-clients"

/**
 * A person's own API keys, for agents such as the llm-wiki MCP server in
 * Claude. A new key is shown once, with the MCP settings that use it.
 */

interface KeyRow {
  id: string
  prefix: string
  label: string
  createdAt: string
  lastUsedAt: string | null
  kind: "personal" | "service"
  scopes: string[] | null
  projectIds: string[]
  expiresAt: string | null
  expired: boolean
  ratePerSecond: number | null
  rateBurst: number | null
  dailyQuota: number | null
  requestsToday: number
}

function errorText(err: unknown) {
  return err instanceof Error ? err.message : String(err)
}

export function mcpConfigFor(origin: string, key: string): string {
  return JSON.stringify(
    {
      mcpServers: {
        "llm-wiki": {
          command: "node",
          args: ["<path to llm_wiki>/mcp-server/dist/src/index.js"],
          env: { LLM_WIKI_API_BASE_URL: origin, LLM_WIKI_API_TOKEN: key },
        },
      },
    },
    null,
    2,
  )
}

export function httpMcpConfigFor(origin: string, key: string): string {
  return JSON.stringify({
    mcpServers: {
      "llm-wiki": {
        type: "http",
        url: new URL("/mcp", origin).href,
        headers: { Authorization: `Bearer ${key}` },
      },
    },
  }, null, 2)
}

function CopyButton({ text, label }: { text: string; label: string }) {
  const [done, setDone] = useState(false)
  return (
    <button
      type="button"
      className="inline-flex items-center gap-1 rounded border px-2 py-1 text-xs hover:bg-accent"
      onClick={async () => {
        await navigator.clipboard.writeText(text).catch(() => undefined)
        setDone(true)
        setTimeout(() => setDone(false), 1500)
      }}
    >
      <Copy className="h-3.5 w-3.5" />
      {done ? "Copied" : label}
    </button>
  )
}

export function HostedMcpSection() {
  const { t } = useTranslation()
  const [keysOpen, setKeysOpen] = useState(false)
  return (
    <section className="space-y-4">
      <div>
        <h2 className="text-lg font-semibold">{t("settings.sections.apiServer.title")}</h2>
        <p className="text-sm text-muted-foreground">{t("settings.sections.apiServer.hostedDescription")}</p>
      </div>
      <div>
        <p className="mb-2 text-sm text-muted-foreground">{t("settings.sections.apiServer.hostedEndpoint")}</p>
        <div className="flex flex-wrap items-center gap-2">
          <code className="break-all rounded-md bg-muted px-3 py-2 text-xs">{new URL("/mcp", window.location.origin).href}</code>
          <CopyButton text={new URL("/mcp", window.location.origin).href} label={t("settings.sections.apiServer.copy")} />
        </div>
      </div>
      <Button type="button" variant="outline" onClick={() => setKeysOpen(true)}>
        <KeyRound className="h-4 w-4" />
        {t("settings.sections.apiServer.hostedManageKeys")}
      </Button>
      {keysOpen && <ApiKeysDialog onClose={() => setKeysOpen(false)} />}
      <ConnectClientsSection />
    </section>
  )
}

const SCOPES: { id: string; label: string }[] = [
  { id: "memory:read", label: "Read memory" },
  { id: "memory:write", label: "Write memory" },
  { id: "knowledge:read", label: "Read knowledge (wiki, sources, graph)" },
  { id: "knowledge:write", label: "Write knowledge (sync, records)" },
]

interface ProjectRow {
  id: string
  name: string
}

interface WebhookRow {
  id: string
  url: string
  projectId: string
  events: string[]
  description: string
  active: boolean
  failures: number
  lastStatus: number | null
  lastError: string | null
  lastDeliveryAt: string | null
}

const field = "rounded-md border bg-background px-2 py-1.5"
const small = "inline-flex items-center gap-1 rounded border px-2 py-1 text-xs hover:bg-accent disabled:opacity-50"

function keySummary(k: KeyRow, projects: ProjectRow[]): string {
  const parts: string[] = [k.kind === "service" ? "Service key (acts for your end users)" : "Personal key"]
  parts.push(k.scopes ? k.scopes.join(", ") : "full access")
  if (k.projectIds.length) parts.push(k.projectIds.map((id) => projects.find((p) => p.id === id)?.name ?? id).join(", "))
  if (k.expired) parts.push("expired")
  else if (k.expiresAt) parts.push(`expires ${new Date(k.expiresAt).toLocaleDateString()}`)
  if (k.ratePerSecond || k.rateBurst) parts.push(`${k.ratePerSecond ?? "default"}/s, burst ${k.rateBurst ?? "default"}`)
  if (k.dailyQuota) parts.push(`${k.requestsToday}/${k.dailyQuota} today`)
  else parts.push(`${k.requestsToday} requests today`)
  return parts.join(" · ")
}

export function ApiKeysDialog({ onClose }: { onClose: () => void }) {
  const [keys, setKeys] = useState<KeyRow[]>([])
  const [projects, setProjects] = useState<ProjectRow[]>([])
  const [label, setLabel] = useState("Claude MCP")
  const [kind, setKind] = useState<"personal" | "service">("personal")
  const [limited, setLimited] = useState(false)
  const [scopes, setScopes] = useState<string[]>(["memory:read", "memory:write", "knowledge:read"])
  const [projectIds, setProjectIds] = useState<string[]>([])
  const [expires, setExpires] = useState("")
  const [rate, setRate] = useState("")
  const [quota, setQuota] = useState("")
  const [more, setMore] = useState(false)
  const [fresh, setFresh] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const load = useCallback(async () => {
    try {
      setKeys((await serverJson<{ keys: KeyRow[] }>("/api/v1/auth/keys")).keys)
    } catch (err) {
      setError(errorText(err))
    }
  }, [])

  useEffect(() => {
    void load()
    serverJson<{ projects: ProjectRow[] }>("/api/v1/agent/projects")
      .then((r) => setProjects(r.projects ?? []))
      .catch(() => undefined)
  }, [load])

  const create = async () => {
    setBusy(true)
    setError(null)
    try {
      const body: Record<string, unknown> = { label, kind }
      if (limited || kind === "service") body.scopes = scopes
      if (projectIds.length) body.projectIds = projectIds
      if (expires) body.expiresInDays = Number(expires)
      if (rate.trim()) body.ratePerSecond = Number(rate)
      if (quota.trim()) body.dailyQuota = Number(quota)
      const res = await serverJson<{ key: { key: string } }>("/api/v1/auth/keys", { method: "POST", body: JSON.stringify(body) })
      setFresh(res.key.key)
      await load()
    } catch (err) {
      setError(errorText(err))
    } finally {
      setBusy(false)
    }
  }

  const toggle = (list: string[], value: string) => (list.includes(value) ? list.filter((v) => v !== value) : [...list, value])
  const origin = window.location.origin
  return (
    <div className="fixed inset-0 z-[60] flex items-center justify-center bg-black/40 p-4" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="flex max-h-[90vh] w-full max-w-2xl flex-col rounded-lg border bg-background text-sm shadow-xl">
        <div className="flex items-center gap-2 border-b px-4 py-3">
          <KeyRound className="h-4 w-4" />
          <span className="font-medium">API keys and webhooks</span>
          <button type="button" onClick={onClose} className="ml-auto rounded p-1 hover:bg-accent" aria-label="Close API keys">
            <X className="h-4 w-4" />
          </button>
        </div>
        <div className="space-y-5 overflow-auto p-4">
          <p className="text-muted-foreground">
            A <b>personal key</b> lets an agent, such as the MCP connection in Claude, work with the projects you can open, as you. A <b>service key</b> is
            for a product with many end users: it stores and finds memories for the <code>userId</code> it sends, each end user kept apart. Keys can be
            limited to some permissions and projects, expire, and have their own request limits. API description:{" "}
            <a className="underline" href="/api/v1/agent/openapi.json" target="_blank" rel="noreferrer">
              OpenAPI
            </a>
            .
          </p>

          {fresh ? (
            <div className="space-y-2 rounded-md border border-primary/40 bg-primary/5 p-3">
              <div className="font-medium">Copy your key now. It won't be shown again.</div>
              <code className="block break-all rounded bg-muted px-2 py-1 text-xs">{fresh}</code>
              <div className="flex flex-wrap gap-2">
                <CopyButton text={fresh} label="Copy key" />
                <CopyButton text={httpMcpConfigFor(origin, fresh)} label="Copy HTTP MCP settings" />
                <CopyButton text={mcpConfigFor(origin, fresh)} label="Copy local bridge settings" />
              </div>
              <p className="text-xs text-muted-foreground">
                For direct access, use Streamable HTTP at <code>{new URL("/mcp", origin).href}</code> with the API key as an Authorization bearer token.
                For a stdio client, use the local bridge settings and replace the path with where you built the MCP bridge.
              </p>
              <button type="button" className="text-xs underline" onClick={() => setFresh(null)}>
                Done
              </button>
            </div>
          ) : (
            <form
              className="space-y-3 rounded-md border p-3"
              onSubmit={(e) => {
                e.preventDefault()
                void create()
              }}
            >
              <div className="flex flex-wrap gap-2">
                <input className={`${field} min-w-0 flex-1`} value={label} onChange={(e) => setLabel(e.target.value)} placeholder="What the key is for" aria-label="Key name" />
                <select className={field} value={kind} onChange={(e) => setKind(e.target.value as "personal" | "service")} aria-label="Key kind">
                  <option value="personal">Personal key</option>
                  <option value="service">Service key</option>
                </select>
                <select className={field} value={expires} onChange={(e) => setExpires(e.target.value)} aria-label="Expiry">
                  <option value="">Never expires</option>
                  <option value="7">Expires in 7 days</option>
                  <option value="30">Expires in 30 days</option>
                  <option value="90">Expires in 90 days</option>
                  <option value="365">Expires in 1 year</option>
                </select>
              </div>
              <div className="space-y-1">
                {kind === "personal" && (
                  <label className="flex items-center gap-2">
                    <input type="checkbox" checked={limited} onChange={(e) => setLimited(e.target.checked)} />
                    Limit what it may do (otherwise full access, like you)
                  </label>
                )}
                {(limited || kind === "service") && (
                  <div className="grid grid-cols-1 gap-1 pl-6 sm:grid-cols-2">
                    {SCOPES.map((s) => (
                      <label key={s.id} className="flex items-center gap-2 text-xs">
                        <input type="checkbox" checked={scopes.includes(s.id)} onChange={() => setScopes(toggle(scopes, s.id))} />
                        {s.label}
                      </label>
                    ))}
                  </div>
                )}
              </div>
              <button type="button" className="text-xs underline" onClick={() => setMore(!more)}>
                {more ? "Fewer options" : "Projects and limits"}
              </button>
              {more && (
                <div className="space-y-2">
                  <div>
                    <div className="mb-1 text-xs text-muted-foreground">Projects (none chosen: every project you can open)</div>
                    <div className="flex flex-wrap gap-2">
                      {projects.map((p) => (
                        <label key={p.id} title={`Project id: ${p.id}`} className="flex items-center gap-1 rounded border px-2 py-1 text-xs">
                          <input type="checkbox" checked={projectIds.includes(p.id)} onChange={() => setProjectIds(toggle(projectIds, p.id))} />
                          {p.name}
                        </label>
                      ))}
                    </div>
                  </div>
                  <div className="flex flex-wrap gap-2">
                    <input className={`${field} w-44`} inputMode="decimal" value={rate} onChange={(e) => setRate(e.target.value)} placeholder="Requests a second" aria-label="Requests a second" />
                    <input className={`${field} w-44`} inputMode="numeric" value={quota} onChange={(e) => setQuota(e.target.value)} placeholder="Daily quota" aria-label="Daily quota" />
                  </div>
                  <p className="text-xs text-muted-foreground">Empty: the server's limits. The quota resets at 00:00 UTC.</p>
                </div>
              )}
              <button type="submit" disabled={busy || ((limited || kind === "service") && scopes.length === 0)} className="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-50">
                Create key
              </button>
            </form>
          )}

          <div>
            <div className="mb-1 text-xs font-medium uppercase text-muted-foreground">Your keys</div>
            {keys.length === 0 ? (
              <p className="text-muted-foreground">No keys yet.</p>
            ) : (
              <ul className="divide-y rounded-md border">
                {keys.map((k) => (
                  <li key={k.id} className="flex items-center gap-3 px-3 py-2">
                    <div className="min-w-0 flex-1">
                      <div className="truncate font-medium">{k.label}</div>
                      <div className="text-xs text-muted-foreground">
                        {k.prefix}… · created {timeAgo(k.createdAt)} · {k.lastUsedAt ? `last used ${timeAgo(k.lastUsedAt)}` : "never used"}
                      </div>
                      <div className="text-xs text-muted-foreground">{keySummary(k, projects)}</div>
                    </div>
                    <button
                      type="button"
                      title="Revoke"
                      className="rounded p-1 hover:bg-accent hover:text-destructive"
                      onClick={async () => {
                        if (!window.confirm(`Revoke "${k.label}"? Agents using it stop working.`)) return
                        try {
                          await serverJson(`/api/v1/auth/keys/${encodeURIComponent(k.id)}/revoke`, { method: "POST", body: "{}" })
                          await load()
                        } catch (err) {
                          setError(errorText(err))
                        }
                      }}
                    >
                      <Trash2 className="h-4 w-4" />
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </div>

          <WebhooksSection projects={projects} onError={setError} />
          {error && <p className="text-xs text-destructive">{error}</p>}
        </div>
      </div>
    </div>
  )
}

/** Webhooks: memory changes POSTed to the person's endpoint, signed. */
function WebhooksSection({ projects, onError }: { projects: ProjectRow[]; onError: (e: string | null) => void }) {
  const [hooks, setHooks] = useState<WebhookRow[]>([])
  const [url, setUrl] = useState("")
  const [project, setProject] = useState("current")
  const [secret, setSecret] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<string | null>(null)

  const load = useCallback(async () => {
    try {
      setHooks((await serverJson<{ webhooks: WebhookRow[] }>("/api/v1/agent/webhooks")).webhooks)
    } catch (err) {
      onError(errorText(err))
    }
  }, [onError])

  useEffect(() => {
    void load()
  }, [load])

  const call = async (path: string, method: string, body?: unknown) => {
    onError(null)
    return serverJson<Record<string, unknown>>(`/api/v1/agent/webhooks${path}`, { method, body: body === undefined ? undefined : JSON.stringify(body) })
  }

  return (
    <div className="space-y-2">
      <div className="text-xs font-medium uppercase text-muted-foreground">Webhooks</div>
      <p className="text-xs text-muted-foreground">
        Memory changes (added, replaced, updated, approved, deleted) are sent to your HTTPS endpoint in signed batches, only those you could read. Check
        the <code>X-Memoryx-Signature</code> header with the secret (the SDKs' <code>verify_webhook</code>).
      </p>
      {secret && (
        <div className="space-y-1 rounded-md border border-primary/40 bg-primary/5 p-2">
          <div className="text-xs font-medium">Signing secret, shown once:</div>
          <code className="block break-all rounded bg-muted px-2 py-1 text-xs">{secret}</code>
          <div className="flex gap-2">
            <CopyButton text={secret} label="Copy secret" />
            <button type="button" className="text-xs underline" onClick={() => setSecret(null)}>
              Done
            </button>
          </div>
        </div>
      )}
      <form
        className="flex flex-wrap gap-2"
        onSubmit={async (e) => {
          e.preventDefault()
          setBusy(true)
          try {
            const res = await call("", "POST", { url, projectId: project })
            setSecret(String(res.secret ?? ""))
            setUrl("")
            await load()
          } catch (err) {
            onError(errorText(err))
          } finally {
            setBusy(false)
          }
        }}
      >
        <input className={`${field} min-w-0 flex-1`} value={url} onChange={(e) => setUrl(e.target.value)} placeholder="https://example.com/memoryx-webhook" aria-label="Webhook URL" />
        <select className={field} value={project} onChange={(e) => setProject(e.target.value)} aria-label="Webhook project">
          <option value="current">My project</option>
          {projects.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
          <option value="org">Organisation memory</option>
        </select>
        <button type="submit" disabled={busy || !url.trim()} className="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-50">
          Add webhook
        </button>
      </form>
      {note && <p className="text-xs text-muted-foreground">{note}</p>}
      {hooks.length > 0 && (
        <ul className="divide-y rounded-md border">
          {hooks.map((h) => (
            <li key={h.id} className="flex flex-wrap items-center gap-2 px-3 py-2">
              <div className="min-w-0 flex-1">
                <div className="truncate font-medium">{h.url}</div>
                <div className="text-xs text-muted-foreground">
                  {h.projectId === "org" ? "Organisation memory" : projects.find((p) => p.id === h.projectId)?.name ?? h.projectId} ·{" "}
                  {h.active ? "on" : "off"}
                  {h.lastDeliveryAt ? ` · last sent ${timeAgo(h.lastDeliveryAt)}` : ""}
                  {h.failures ? ` · ${h.failures} failures` : ""}
                  {h.lastError ? ` · ${h.lastError}` : ""}
                </div>
              </div>
              <button
                type="button"
                className={small}
                onClick={async () => {
                  try {
                    const res = await call(`/${encodeURIComponent(h.id)}/test`, "POST", {})
                    setNote(res.ok ? `Ping delivered (HTTP ${String(res.status)}).` : `Ping failed: ${String(res.error ?? `HTTP ${String(res.status)}`)}`)
                  } catch (err) {
                    onError(errorText(err))
                  }
                }}
              >
                Test
              </button>
              <button
                type="button"
                className={small}
                onClick={async () => {
                  try {
                    await call(`/${encodeURIComponent(h.id)}/${h.active ? "disable" : "enable"}`, "POST", {})
                    await load()
                  } catch (err) {
                    onError(errorText(err))
                  }
                }}
              >
                {h.active ? "Turn off" : "Turn on"}
              </button>
              <button
                type="button"
                title="Delete webhook"
                className="rounded p-1 hover:bg-accent hover:text-destructive"
                onClick={async () => {
                  if (!window.confirm(`Delete the webhook to ${h.url}?`)) return
                  try {
                    await call(`/${encodeURIComponent(h.id)}`, "DELETE")
                    await load()
                  } catch (err) {
                    onError(errorText(err))
                  }
                }}
              >
                <Trash2 className="h-4 w-4" />
              </button>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}
