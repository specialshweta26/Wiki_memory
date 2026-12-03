# Standalone web server (no desktop app)

Goal: the web app runs entirely against `llm-wiki-server`, a headless binary
that serves the web build, signs users in, and runs every backend command.
The desktop app is not needed and is not involved.

## Seam

In web mode the browser already sends every backend call to one endpoint:
`invoke(command, args)` → `POST /api/v1/bridge {command, args}`
(`src/web/shims/core.ts`). The server implements that endpoint itself.
The React app stays the same; only the shims change.

| Browser piece | Desktop app (today) | Standalone server |
|---|---|---|
| `invoke` | bridge in Agilitas-Mind.app | `/api/v1/bridge` in the server, signed-in, path-checked |
| Settings store (`plugin-store`) | localStorage | per-user settings on the server; secrets never sent to the browser |
| Events (`listen`) | none in web mode | long-poll `/api/v1/events` (chat streaming, progress) |
| File dialogs | local-files bridge | upload to the user's workspace; workspace picker |
| LLM calls from the browser (wiki building) | browser → provider with the user's key | browser → `/api/v1/llm/*` proxy → provider with the server's key |

## Server (`src-tauri/src/server/`, binary `llm-wiki-server`)

- **Config** from environment variables:
  - `LLM_WIKI_DATA_DIR`, `LLM_WIKI_DATABASE_URL` (Postgres + pgvector) and `LLM_WIKI_BIND`;
  - `LLM_WIKI_WEB_DIR`: the built web app;
  - `LLM_WIKI_LLM` and `LLM_WIKI_EMBEDDING`: JSON in the app's own format;
  - `LLM_WIKI_ADMIN_EMAIL` and `LLM_WIKI_ADMIN_PASSWORD`: the first admin.
- **Accounts** reuse `commands/tenancy.rs`: orgs, users, shared and personal workspaces, memberships and `lwk_` keys. New: password hashes (Argon2) and sessions in an HttpOnly cookie. On first start, the server creates the org, the admin and a "Company" shared workspace.
- **Bridge:**
  - A dispatch table generated from the command signatures (66 plain commands).
  - Server versions of chat (with streaming events), cancel, graph build and figure indexing.
  - Desktop-only commands (CLI spawn, Finder, window) return a clear error.
- **Guards:**
  - Every path argument must resolve inside a workspace the user can read. Write commands need `owner` or `editor`.
  - LLM, embedding and search configs sent by the browser are replaced with the server's.
  - Admin-only: source-index and proxy configuration.
- **Uploads:** `POST /api/v1/upload?workspace=…&dir=raw/sources` (raw body + file name).
- **Static files:** the web build with SPA fallback; same origin, so the cookie works and CORS is not needed.

## Packaging

A Dockerfile has three stages:
1. Node, to build the web app.
2. Rust, to build `llm-wiki-server`. It needs the GTK/WebKit dev libraries, because the crate still links Tauri. A later step makes Tauri optional.
3. A Debian runtime.

`docker-compose.yml` runs the server and `pgvector/pgvector:pg16`.

## Later
- Make Tauri an optional dependency (smaller image, no GTK).
- OIDC sign-in.
- Per-org model settings.
- Background ingest jobs (today the browser drives ingest through the proxy).
- Row-level security.

## Status (2026-11-30): built and tested locally

Verified with the desktop app not involved (server on 127.0.0.1:8080, its own database):
- Sign-in works, and the app opens shared and personal workspaces.
- A document can be uploaded, extracted, indexed and asked about in chat: the right answer, cited to the uploaded file.
- Chat streams through the event queue.
- The LLM proxy answers with the server's model, and no key reaches the browser.

Refused:
- paths outside the user's workspaces, including `../` escapes;
- writes to read-only workspaces;
- desktop-only commands;
- requests without a session (401) and cross-site requests (403);
- another user's personal workspace, and non-admin calls to admin routes.

Tests: `server::` unit tests (path guard, managed settings, cross-site check, events), `bootstrap_login_session_logout` (Postgres), and the tenancy tests.

### Run it

Local test:
1. `npm run build:server-web`
2. `cargo build --bin llm-wiki-server` (in `src-tauri`)
3. `scripts/run-local-server.sh`. It reads `server.local.env`, which is git-ignored, and takes the models from the desktop app's settings.
4. Open http://127.0.0.1:8080.

Docker: `cp server.example.env server.env`, fill it in, then `docker compose -f docker-compose.server.yml up -d --build`. The Docker image has not been built yet; the Docker daemon was not running.

Front-end development against a running server: `LLM_WIKI_SERVER_URL=http://127.0.0.1:8080 npm run dev:server`.

### Known gaps
- Wiki building (ingest) still runs in the browser tab, through the server's LLM proxy. Closing the tab stops an import in progress.
- No password reset or invitations by email yet; admins create accounts with `POST /api/v1/admin/users`.
- Export, archive import and the file-history "save as" dialogs have no browser equivalent yet.
- AnyTXT and the Claude/Codex CLI providers are desktop-only.
- `/api/v1/bridge` in the desktop app's local web mode still has no token check (desktop only; the standalone server always requires sign-in).
