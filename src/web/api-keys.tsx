import { useCallback, useEffect, useState } from "react"
import { Copy, KeyRound, Trash2, X } from "lucide-react"
import { useTranslation } from "react-i18next"
import { Button } from "@/components/ui/button"
import { serverJson } from "@/web/shims/server"
import { timeAgo } from "@/web/admin-console"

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
    </section>
  )
}

export function ApiKeysDialog({ onClose }: { onClose: () => void }) {
  const [keys, setKeys] = useState<KeyRow[]>([])
  const [label, setLabel] = useState("Claude MCP")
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
  }, [load])

  const origin = window.location.origin
  return (
    <div className="fixed inset-0 z-[60] flex items-center justify-center bg-black/40 p-4" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="flex max-h-[90vh] w-full max-w-lg flex-col rounded-lg border bg-background text-sm shadow-xl">
        <div className="flex items-center gap-2 border-b px-4 py-3">
          <KeyRound className="h-4 w-4" />
          <span className="font-medium">API keys for agents</span>
          <button type="button" onClick={onClose} className="ml-auto rounded p-1 hover:bg-accent" aria-label="Close API keys">
            <X className="h-4 w-4" />
          </button>
        </div>
        <div className="space-y-4 overflow-auto p-4">
          <p className="text-muted-foreground">
            A key lets an agent, such as the llm-wiki MCP connection in Claude, search, read and chat with the projects you can open, as you. It can change
            only what you can change.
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
              className="flex gap-2"
              onSubmit={async (e) => {
                e.preventDefault()
                setBusy(true)
                setError(null)
                try {
                  const res = await serverJson<{ key: { key: string } }>("/api/v1/auth/keys", { method: "POST", body: JSON.stringify({ label }) })
                  setFresh(res.key.key)
                  await load()
                } catch (err) {
                  setError(errorText(err))
                } finally {
                  setBusy(false)
                }
              }}
            >
              <input
                className="flex-1 rounded-md border bg-background px-2 py-1.5"
                value={label}
                onChange={(e) => setLabel(e.target.value)}
                placeholder="What the key is for"
                aria-label="Key name"
              />
              <button type="submit" disabled={busy} className="rounded-md bg-primary px-3 py-1.5 text-xs font-medium text-primary-foreground disabled:opacity-50">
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
          {error && <p className="text-xs text-destructive">{error}</p>}
        </div>
      </div>
    </div>
  )
}
