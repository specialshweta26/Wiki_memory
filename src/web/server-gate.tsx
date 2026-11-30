import { useCallback, useEffect, useState, type ReactNode } from "react"
import { SIGNED_OUT_EVENT, getMe, serverJson, type ServerMe } from "@/web/shims/server"

/**
 * Sign-in for the web app served by llm-wiki-server. Shows a login form until
 * the session is valid, then the app with a small account bar.
 */
export function ServerGate({ children }: { children: ReactNode }) {
  const [me, setMe] = useState<ServerMe | null>(null)
  const [checking, setChecking] = useState(true)

  const refresh = useCallback(async () => {
    try {
      setMe(await getMe())
    } catch {
      setMe(null)
    } finally {
      setChecking(false)
    }
  }, [])

  useEffect(() => {
    void refresh()
    const signedOut = () => setMe(null)
    window.addEventListener(SIGNED_OUT_EVENT, signedOut)
    return () => window.removeEventListener(SIGNED_OUT_EVENT, signedOut)
  }, [refresh])

  if (checking) return null
  if (!me) return <LoginForm onSignedIn={() => window.location.reload()} />
  return (
    <>
      {children}
      <AccountBar me={me} />
    </>
  )
}

function LoginForm({ onSignedIn }: { onSignedIn: () => void }) {
  const [email, setEmail] = useState("")
  const [password, setPassword] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  return (
    <div className="flex min-h-screen items-center justify-center bg-background px-4 text-foreground">
      <form
        className="w-full max-w-sm space-y-4 rounded-lg border bg-card p-6 shadow-sm"
        onSubmit={async (e) => {
          e.preventDefault()
          setBusy(true)
          setError(null)
          try {
            await serverJson("/api/v1/auth/login", { method: "POST", body: JSON.stringify({ email, password }) })
            onSignedIn()
          } catch (err) {
            setError(err instanceof Error ? err.message : String(err))
          } finally {
            setBusy(false)
          }
        }}
      >
        <div>
          <h1 className="text-xl font-semibold">LLM Wiki</h1>
          <p className="text-sm text-muted-foreground">Sign in to your organization's knowledge base.</p>
        </div>
        <label className="block space-y-1 text-sm">
          <span>Email</span>
          <input
            className="w-full rounded-md border bg-background px-3 py-2"
            type="email"
            autoComplete="username"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            required
          />
        </label>
        <label className="block space-y-1 text-sm">
          <span>Password</span>
          <input
            className="w-full rounded-md border bg-background px-3 py-2"
            type="password"
            autoComplete="current-password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            required
          />
        </label>
        {error && <p className="text-sm text-destructive">{error}</p>}
        <button
          type="submit"
          disabled={busy}
          className="w-full rounded-md bg-primary px-3 py-2 text-sm font-medium text-primary-foreground disabled:opacity-60"
        >
          {busy ? "Signing in…" : "Sign in"}
        </button>
      </form>
    </div>
  )
}

function AccountBar({ me }: { me: ServerMe }) {
  const [open, setOpen] = useState(false)
  return (
    <div className="fixed bottom-3 right-3 z-50 flex flex-col items-end text-xs">
      {open && (
        <div className="mb-2 w-64 rounded-md border bg-popover p-3 text-popover-foreground shadow-md">
          <div className="font-medium">{me.user.name || me.user.email}</div>
          <div className="text-muted-foreground">{me.user.email}</div>
          <div className="mt-1 text-muted-foreground">
            {me.org.name} · {me.user.role}
          </div>
          <div className="mt-2 space-y-0.5">
            {me.workspaces.map((w) => (
              <div key={w.id} className="truncate text-muted-foreground">
                {w.kind === "personal" ? "Personal" : w.name} · {w.role}
              </div>
            ))}
          </div>
          <button
            type="button"
            className="mt-3 w-full rounded border px-2 py-1 hover:bg-accent"
            onClick={async () => {
              await serverJson("/api/v1/auth/logout", { method: "POST" }).catch(() => undefined)
              window.location.reload()
            }}
          >
            Sign out
          </button>
        </div>
      )}
      <button
        type="button"
        onClick={() => setOpen(!open)}
        className="rounded-full border bg-background/90 px-3 py-1 shadow-sm backdrop-blur hover:bg-accent"
        title={me.user.email}
      >
        {me.user.email}
      </button>
    </div>
  )
}
