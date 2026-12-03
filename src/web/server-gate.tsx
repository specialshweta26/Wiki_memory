import { useCallback, useEffect, useState, type ReactNode } from "react"
import { SIGNED_OUT_EVENT, getMe, serverJson, type ServerMe } from "@/web/shims/server"
import { AdminConsole } from "@/web/admin-console"
import { NotificationBell } from "@/web/collab"
import { ApiKeysDialog } from "@/web/api-keys"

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

  const inviteToken = window.location.pathname.match(/^\/invite\/([A-Za-z0-9_-]+)$/)?.[1]
  if (inviteToken) {
    return <AcceptInvite token={inviteToken} />
  }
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
          <h1 className="text-xl font-semibold">Agilitas-Mind</h1>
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

/** `/invite/<token>`: set a name and password to join the organization. */
function AcceptInvite({ token }: { token: string }) {
  const [invite, setInvite] = useState<{ email: string; orgName: string; role: string } | null>(null)
  const [name, setName] = useState("")
  const [password, setPassword] = useState("")
  const [confirm, setConfirm] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  useEffect(() => {
    serverJson<{ invite: { email: string; orgName: string; role: string } }>(`/api/v1/invites/${encodeURIComponent(token)}`)
      .then((b) => setInvite(b.invite))
      .catch((err) => setError(err instanceof Error ? err.message : String(err)))
  }, [token])
  return (
    <div className="flex min-h-screen items-center justify-center bg-background px-4 text-foreground">
      <form
        className="w-full max-w-sm space-y-4 rounded-lg border bg-card p-6 shadow-sm"
        onSubmit={async (e) => {
          e.preventDefault()
          if (password !== confirm) {
            setError("The passwords do not match")
            return
          }
          setBusy(true)
          setError(null)
          try {
            await serverJson(`/api/v1/invites/${encodeURIComponent(token)}/accept`, { method: "POST", body: JSON.stringify({ name, password }) })
            window.location.replace("/")
          } catch (err) {
            setError(err instanceof Error ? err.message : String(err))
          } finally {
            setBusy(false)
          }
        }}
      >
        <div>
          <h1 className="text-xl font-semibold">Join {invite?.orgName ?? "Agilitas-Mind"}</h1>
          <p className="text-sm text-muted-foreground">
            {invite ? `You were invited as ${invite.email}. Choose your name and a password.` : error ? "" : "Checking your invitation…"}
          </p>
        </div>
        {invite && (
          <>
            <label className="block space-y-1 text-sm">
              <span>Your name</span>
              <input className="w-full rounded-md border bg-background px-3 py-2" value={name} onChange={(e) => setName(e.target.value)} autoComplete="name" required />
            </label>
            <label className="block space-y-1 text-sm">
              <span>Password (at least 10 characters)</span>
              <input className="w-full rounded-md border bg-background px-3 py-2" type="password" minLength={10} autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} required />
            </label>
            <label className="block space-y-1 text-sm">
              <span>Confirm password</span>
              <input className="w-full rounded-md border bg-background px-3 py-2" type="password" minLength={10} autoComplete="new-password" value={confirm} onChange={(e) => setConfirm(e.target.value)} required />
            </label>
          </>
        )}
        {error && <p className="text-sm text-destructive">{error}</p>}
        {invite ? (
          <button type="submit" disabled={busy} className="w-full rounded-md bg-primary px-3 py-2 text-sm font-medium text-primary-foreground disabled:opacity-60">
            {busy ? "Creating your account…" : "Join"}
          </button>
        ) : (
          error && <a className="block text-center text-sm underline" href="/">Go to sign in</a>
        )}
      </form>
    </div>
  )
}

function initials(me: ServerMe) {
  const source = me.user.name?.trim() || me.user.email
  const parts = source.split(/[\s@._-]+/).filter(Boolean)
  return ((parts[0]?.[0] ?? "?") + (parts.length > 1 ? parts[1][0] : "")).toUpperCase()
}

function AccountBar({ me }: { me: ServerMe }) {
  const [open, setOpen] = useState(false)
  const [admin, setAdmin] = useState(false)
  const [keys, setKeys] = useState(false)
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
          {me.user.role === "admin" && (
            <button
              type="button"
              className="mt-3 w-full rounded border px-2 py-1 hover:bg-accent"
              onClick={() => {
                setOpen(false)
                setAdmin(true)
              }}
            >
              Admin console
            </button>
          )}
          <button
            type="button"
            className="mt-2 w-full rounded border px-2 py-1 hover:bg-accent"
            onClick={() => {
              setOpen(false)
              setKeys(true)
            }}
          >
            API keys for agents
          </button>
          <button
            type="button"
            className="mt-2 w-full rounded border px-2 py-1 hover:bg-accent"
            onClick={async () => {
              await serverJson("/api/v1/auth/logout", { method: "POST" }).catch(() => undefined)
              window.location.reload()
            }}
          >
            Sign out
          </button>
        </div>
      )}
      <div className="flex items-center gap-2">
        <NotificationBell />
        <button
          type="button"
          onClick={() => setOpen(!open)}
          className="flex h-8 w-8 items-center justify-center rounded-full border bg-background/90 text-[11px] font-semibold uppercase shadow-sm backdrop-blur hover:bg-accent"
          title={me.user.email}
          aria-label={`Account: ${me.user.email}`}
        >
          {initials(me)}
        </button>
      </div>
      {admin && <AdminConsole selfId={me.user.id} onClose={() => setAdmin(false)} />}
      {keys && <ApiKeysDialog onClose={() => setKeys(false)} />}
    </div>
  )
}
