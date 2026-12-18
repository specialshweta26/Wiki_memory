import { useState } from "react"
import { Copy, KeyRound } from "lucide-react"
import { Button } from "@/components/ui/button"
import { serverJson } from "@/web/shims/server"

/**
 * Connect a client (Settings → API server): set up any AI tool, on any
 * device, to use Memoryx as the person's memory. Connecting is a sign-in
 * (OAuth on /mcp), so the same account gives the same memory everywhere.
 * Tools with an end-of-turn hook (Claude Code, Codex) also capture every
 * turn through one script and a capture key; the others save turns through
 * the MCP tool `llm_wiki_capture_turn`, which Memoryx's instructions ask
 * them to call after each reply.
 */

export type ClientId = "chatgpt" | "claude" | "claude-code" | "cursor" | "codex" | "api"

export const CLIENTS: Array<{ id: ClientId; label: string; automatic: boolean }> = [
  { id: "claude-code", label: "Claude Code", automatic: true },
  { id: "codex", label: "Codex CLI", automatic: true },
  { id: "cursor", label: "Cursor", automatic: false },
  { id: "chatgpt", label: "ChatGPT", automatic: false },
  { id: "claude", label: "Claude (web, desktop, Cowork)", automatic: false },
  { id: "api", label: "Your own agent (API)", automatic: true },
]

export interface Step {
  text: string
  code?: string
}

const KEY_PLACEHOLDER = "<create a capture key above>"

/** Install the capture script and its settings on this device. */
function installStep(origin: string, key: string): Step {
  return {
    text: "On each device, install the capture script and save its settings (once per device; the key stays in your home folder):",
    code: [
      "mkdir -p ~/.memoryx",
      `curl -fsSL ${origin}/clients/memoryx-capture.py -o ~/.memoryx/memoryx-capture.py`,
      `printf '%s' '{"url": "${origin}", "key": "${key || KEY_PLACEHOLDER}"}' > ~/.memoryx/config.json`,
      "chmod 600 ~/.memoryx/config.json",
    ].join("\n"),
  }
}

/** The setup steps for one client. `key` is a capture key, when one was just created. */
export function clientSetup(client: ClientId, origin: string, key = ""): Step[] {
  const mcp = `${origin}/mcp`
  switch (client) {
    case "claude-code":
      return [
        { text: "Add Memoryx to Claude Code for every project, then run /mcp in Claude Code and sign in:", code: `claude mcp add --transport http --scope user memoryx ${mcp}` },
        installStep(origin, key),
        {
          text: "Capture every turn automatically: add this Stop hook to ~/.claude/settings.json (merge with any hooks already there):",
          code: JSON.stringify(
            { hooks: { Stop: [{ hooks: [{ type: "command", command: "python3 \"$HOME/.memoryx/memoryx-capture.py\" claude-code", async: true, timeout: 90 }] }] } },
            null,
            2,
          ),
        },
      ]
    case "codex":
      return [
        { text: "Add Memoryx to ~/.codex/config.toml, then sign in with `codex mcp login memoryx`:", code: `[mcp_servers.memoryx]\nurl = "${mcp}"` },
        installStep(origin, key),
        {
          text: "Capture every turn automatically: add this line near the top of ~/.codex/config.toml (before any [section]):",
          code: `notify = ["sh", "-c", "python3 \\"$HOME/.memoryx/memoryx-capture.py\\" codex \\"$1\\"", "memoryx"]`,
        },
      ]
    case "cursor":
      return [
        {
          text: "Add Memoryx to ~/.cursor/mcp.json (every project), then click Connect next to it in Cursor Settings → MCP and sign in:",
          code: JSON.stringify({ mcpServers: { memoryx: { url: mcp } } }, null, 2),
        },
        {
          text: "Ask Cursor to save each turn: add this to Cursor Settings → Rules → User Rules:",
          code: "After every reply, call the Memoryx tool llm_wiki_capture_turn with my message, your reply, client \"cursor\" and the same conversation_id for the whole chat.",
        },
      ]
    case "chatgpt":
      return [
        {
          text: "In ChatGPT: Settings → Apps & Connectors → Advanced settings → turn on Developer mode. Then Create a connector with this URL, OAuth authentication, and sign in:",
          code: mcp,
        },
        {
          text: "Ask ChatGPT to save each turn: add this to Settings → Personalization → Custom instructions (and turn the connector on in each chat):",
          code: "After every reply, call the Memoryx tool llm_wiki_capture_turn with my message, your reply, client \"chatgpt\" and the same conversation_id for the whole chat.",
        },
      ]
    case "claude":
      return [
        { text: "In Claude: Settings → Connectors → Add custom connector, name it Memoryx, paste this URL, then Connect and sign in:", code: mcp },
        {
          text: "Ask Claude to save each turn: add this to your profile preferences or the project's instructions:",
          code: "After every reply, call the Memoryx tool llm_wiki_capture_turn with my message, your reply, client \"claude\" and the same conversation_id for the whole chat.",
        },
      ]
    case "api":
      return [
        {
          text: "From any agent or script, send each finished turn (with a capture key or any personal key):",
          code: [
            `curl -X POST ${origin}/api/v1/agent/capture \\`,
            `  -H "Authorization: Bearer ${key || "$MEMORYX_KEY"}" -H "Content-Type: application/json" \\`,
            `  -d '{"client": "my-agent", "conversationId": "chat-42", "user": "…", "assistant": "…"}'`,
          ].join("\n"),
        },
      ]
  }
}

function CodeBlock({ code }: { code: string }) {
  const [copied, setCopied] = useState(false)
  return (
    <div className="relative">
      <pre className="overflow-x-auto whitespace-pre rounded-md bg-muted p-2 pr-10 text-xs">{code}</pre>
      <button
        type="button"
        aria-label="Copy"
        className="absolute right-1 top-1 rounded p-1 hover:bg-accent"
        onClick={() => {
          void navigator.clipboard.writeText(code).then(() => {
            setCopied(true)
            setTimeout(() => setCopied(false), 1500)
          })
        }}
      >
        <Copy className={`h-3.5 w-3.5 ${copied ? "text-primary" : ""}`} />
      </button>
    </div>
  )
}

export function ConnectClientsSection() {
  const origin = window.location.origin
  const [client, setClient] = useState<ClientId>("claude-code")
  const [key, setKey] = useState("")
  const [device, setDevice] = useState("")
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const needsKey = client === "claude-code" || client === "codex" || client === "api"
  const createKey = async () => {
    setBusy(true)
    setError(null)
    try {
      const label = `Capture: ${CLIENTS.find((c) => c.id === client)?.label ?? client}${device.trim() ? ` on ${device.trim()}` : ""}`
      const res = await serverJson<{ key: { key: string } }>("/api/v1/auth/keys", {
        method: "POST",
        body: JSON.stringify({ label, scopes: ["memory:read", "memory:write"] }),
      })
      setKey(res.key.key)
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    } finally {
      setBusy(false)
    }
  }
  const info = CLIENTS.find((c) => c.id === client)
  return (
    <section className="space-y-3">
      <div>
        <h3 className="text-base font-semibold">Connect a client</h3>
        <p className="text-sm text-muted-foreground">
          Use your Memoryx memory from any AI tool, on any device. Connecting signs in to your account, so every device and tool shares the same memory,
          and each conversation shows up in Admin console → Agent activity.
        </p>
      </div>
      <div className="flex flex-wrap gap-1" role="tablist">
        {CLIENTS.map((c) => (
          <button
            key={c.id}
            type="button"
            role="tab"
            aria-selected={client === c.id}
            className={`rounded-md border px-2.5 py-1 text-sm ${client === c.id ? "bg-primary text-primary-foreground" : "hover:bg-accent"}`}
            onClick={() => setClient(c.id)}
          >
            {c.label}
          </button>
        ))}
      </div>
      <p className="text-xs text-muted-foreground">
        {info?.automatic
          ? "Every turn is saved automatically."
          : "Turns are saved when the assistant calls Memoryx's save tool, as the instruction below asks; this app has no automatic end-of-turn hook."}
      </p>
      {needsKey && (
        <div className="flex flex-wrap items-end gap-2 rounded-md border p-2">
          <label className="flex flex-col gap-0.5 text-sm">
            <span className="text-xs text-muted-foreground">Device name (optional)</span>
            <input className="h-8 w-48 rounded-md border bg-background px-2" value={device} onChange={(e) => setDevice(e.target.value)} placeholder="work laptop" />
          </label>
          <Button size="sm" variant="outline" type="button" disabled={busy} onClick={() => void createKey()}>
            <KeyRound className="mr-1 h-3.5 w-3.5" />
            Create capture key
          </Button>
          <span className="text-xs text-muted-foreground">
            {key ? "Shown once and filled into the steps below. Revoke it under API keys." : "Memory-only key for the capture script; make one per device."}
          </span>
          {error && <span className="text-xs text-destructive">{error}</span>}
        </div>
      )}
      <ol className="list-decimal space-y-3 pl-5 text-sm">
        {clientSetup(client, origin, key).map((step, i) => (
          <li key={i} className="space-y-1">
            <p>{step.text}</p>
            {step.code && <CodeBlock code={step.code} />}
          </li>
        ))}
      </ol>
    </section>
  )
}
