# API keys, project ids and SOP ids

What an agent needs from a Memoryx server (Render, GKE or local), and where to
get each one. The examples use the Render deployment,
`https://memoryx.onrender.com`; replace it with your server's address.

| You need | What it is | Where it comes from |
|---|---|---|
| **Service key** | `lwk_…`, used by the bot; keeps each customer's memory separate | Web app → Settings → API + MCP |
| **Feeder key** | `lwk_…`, used to load SOPs (write knowledge) | Web app → Settings → API + MCP |
| **Project id** | `ws_…` or `prj_…`, the project that holds the SOPs | Projects page (click the id to copy), or `GET /api/v1/agent/projects` |
| **SOP ids** | which SOPs are loaded, and their reference codes | your SOP files, and `GET …/files` |

## 1. Create the keys

1. Open `https://memoryx.onrender.com` and sign in. Use the admin account, or
   any member who can **edit** the SOP project.
2. Open **Settings** → **API + MCP** → **Manage keys**.
3. Create the **feeder key**, for loading SOPs:
   - Name: `SOP feeder`
   - Kind: **Personal key**
   - Tick **Limit what it may do**, then tick *Read knowledge* and *Write knowledge*
   - **Projects and limits** → tick the SOP project (after step 2 below you'll know which one)
   - **Create key**, then **Copy key**. It is shown only once.
4. Create the **service key**, for the bot:
   - Name: `Support bot`
   - Kind: **Service key**
   - Permissions: *Read memory*, *Write memory*, *Read knowledge*
   - Optional: the SOP project only, an expiry, a request rate or a daily quota
   - **Create key**, then **Copy key**.
5. Optional, only to use the server's chat model instead of your own OpenAI
   key (`--via-server`): a **personal** key with full access (leave *Limit
   what it may do* unticked).

Lost a key? Revoke it on the same page (bin icon) and create a new one. Keys
can't be shown again.

### Or let people connect your app by signing in

An application with its own users (an assistant, a support product) doesn't
have to ask anyone to copy a key. It can use OAuth 2.1 with PKCE:

1. Read `GET /.well-known/oauth-authorization-server` for the addresses, and
   register once: `POST /oauth/register` with `client_name` and
   `redirect_uris`.
2. Send the person to `/oauth/authorize` with `response_type=code`,
   `client_id`, `redirect_uri`, `state`, `code_challenge`,
   `code_challenge_method=S256` and
   `scope=users memory:read memory:write knowledge:read`. They sign in, pick
   one project and choose Allow. Add `project=ws_…` to start on a project.
3. Exchange the code: `POST /oauth/token` (form-encoded) with
   `grant_type=authorization_code`, `code`, `code_verifier`, `client_id` and
   `redirect_uri`. The answer has `access_token`, `scope` and `project_id`.
4. Use the token as `Authorization: Bearer …` on `/api/v1/agent/…`, exactly
   like a key. To disconnect: `POST /oauth/revoke` with `token`.

| Scope | Gives |
|---|---|
| `users` | a **service key**: your app names its users (`userId`) and each one's memory is kept apart. Without it the token acts as the person who signed in |
| `memory:read`, `memory:write`, `knowledge:read`, `knowledge:write` | the same permissions as on the keys page, in the chosen project only |
| `memory`, `wiki` | what MCP clients use for `/mcp`: the person's own full access. If either is asked for, the others are ignored |

The token doesn't expire. The person sees it under **Manage keys** as
*Connected app: your app's name* and can revoke it there. Signing in again
with the same `client_id` replaces the earlier token, so register one client
per connection if one person may connect several projects.

## 2. Find the project id

**In the web app:** the Projects page shows each project's id under its name
(`ID ws_…`). Click it to copy.

**Or ask the API**, with any of your keys:

```bash
curl -s -H "Authorization: Bearer lwk_YOUR_KEY" https://memoryx.onrender.com/api/v1/agent/projects
```

```json
{"ok": true, "projects": [
  {"id": "ws_a9ccdc12c3b74854bbe8db405ba06397", "name": "Company", "current": false},
  {"id": "ws_1468bd8a5a954d8caee7bd1ca6c9076b", "name": "Admin (personal)", "current": true}
]}
```

Use the `id` of the project the SOPs should live in. A **shared** project
(such as *Company*) is best: every agent and support person reads the same
SOPs. `current` is your personal project, fine for trying things out.

A key limited to some projects lists only those, so this is also a quick
check that the key sees the right project.

## 3. SOP ids

"SOP id" can mean two things; both are set by you, in the files.

**The document id**: the file name without `.md`. The loader
(`feed_sops.py` / `feed-sops.ts`) sends each file with this id, so a file
with the same name replaces its earlier version, and a file you delete
from the folder is removed from the project on the next load. Don't rename
files casually: a rename counts as one SOP removed and a new one added.

**The reference code**: the code in the SOP's title, such as
`# SOP-RET-01: Returns and refunds`. The bot cites it in answers ("per
SOP-RET-01…"), and people can search for it. Pick a scheme
(`SOP-<area>-<number>`) and put it on the first `#` line of each file.

To see which SOPs are loaded in a project:

```bash
curl -s -H "Authorization: Bearer lwk_YOUR_KEY" \
  "https://memoryx.onrender.com/api/v1/agent/projects/PROJECT_ID/files?root=sources&recursive=true" \
  | python3 -c "
import json, sys
def walk(nodes):
    for f in nodes:
        if f['isDir']: walk(f.get('children') or [])
        elif '/sops/' in f['path']: print(f['path'])
walk(json.load(sys.stdin)['files'])"
```

```
raw/sources/sops/support/sop-esc-01-escalation-ac4b504daa.md
raw/sources/sops/support/sop-ret-01-returns-and-refunds-5cd67ba8ea.md
…
```

They are also visible in the web app: open the project → **Sources** →
`sops` → `support`.

## 4. Keep them in a file, not in code

Create an env file outside the repository (or add it to `.gitignore`):

```bash
# render-keys.env: never commit this file
MEMORYX_URL=https://memoryx.onrender.com
SOP_PROJECT_ID=ws_...
MEMORYX_FEEDER_KEY=lwk_...
MEMORYX_SERVICE_KEY=lwk_...
# Python SDK examples read these names:
LLM_WIKI_API_BASE_URL=https://memoryx.onrender.com
# optional
MEMORYX_MODEL_TOKEN=lwk_...
OPENAI_API_KEY=sk-...
```

```bash
chmod 600 render-keys.env
set -a; source render-keys.env; set +a
```

## 5. Check everything before running the bot

```bash
# The service key works, has the right scopes and sees the project:
curl -s -H "Authorization: Bearer $MEMORYX_SERVICE_KEY" "$MEMORYX_URL/api/v1/auth/me" | python3 -m json.tool | head -20
curl -s -H "Authorization: Bearer $MEMORYX_SERVICE_KEY" "$MEMORYX_URL/api/v1/agent/projects" | grep -c "$SOP_PROJECT_ID"
# The SOPs are searchable:
curl -s -X POST -H "Authorization: Bearer $MEMORYX_SERVICE_KEY" -H "Content-Type: application/json" \
  -d '{"query":"refund limit","topK":3}' "$MEMORYX_URL/api/v1/agent/projects/$SOP_PROJECT_ID/sources/search" | head -c 400
```

| Answer | Meaning |
|---|---|
| `401 Sign in required` | Wrong, revoked or expired key |
| `403 … lacks the 'knowledge:write' scope` | Loading SOPs with the service key; use the feeder key |
| `403 This API key can only use the agent API` | Normal for service keys outside `/api/v1/agent` (`/auth/me` is allowed) |
| `404 Unknown project` | Wrong project id, or the key is limited to other projects |
| `429` | The key's rate limit or daily quota; see `Retry-After` |
| Search finds no SOPs | Still indexing (a few minutes after loading), or loaded into another project |
