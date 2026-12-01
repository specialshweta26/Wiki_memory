# Multi-user collaboration: projects, not folders

In the hosted app nobody sees a path. The project is the unit people create,
share and work in. Builds on `standalone-server.md` (sign-in, workspaces,
path guard).

| Concept | What it is | Controlled by |
|---|---|---|
| Organization | The company account | Admins |
| Project | Sources, the wiki built from them, the graph and chats | Its owner |
| Membership | Person → project as owner / editor / viewer | Project owner |
| Visibility | `private` (members only) · `shared` (named people) · `org` (everyone in the org can read) | Project owner |

**Access rule:** a member's role wins. Otherwise an `org` project gives
`viewer`. Otherwise there is no access. Admins do not see private projects
they are not members of, so a private project stays private. Admins manage
people and org-wide settings.

## Phases

1. **Projects and sharing (this phase)**
   - The `llmwiki_projects` and `llmwiki_project_members` tables.
   - An API that names projects by id.
   - A projects home (My projects, Shared with me, Organization), plus "New project" (name, description, visibility) and a Share dialog.
   - Each project is still a folder on the server (`data/workspaces/projects/<id>/<Name>`); its access is added to the path guard.
2. **Server-side wiki building:** a job queue in Postgres and workers. Imports continue after the tab closes, and every member sees progress.
3. **Cloud storage:**
   - raw files move to Cloud Storage;
   - wiki pages become Postgres rows with version history and edit-conflict checks;
   - events go through `LISTEN/NOTIFY`, so several server instances can run.

   The desktop app keeps a local-folder implementation behind the same storage interface.
4. **Collaboration and admin:** activity feed, comments, notifications, email invitations, Google sign-in, groups, an admin console, usage and cost, and an audit log.

## Phase 1 API (server)

| Route | Who | Does |
|---|---|---|
| `GET /api/v1/projects` | signed in | Projects you can open, with your role. Legacy workspaces are listed as projects. |
| `POST /api/v1/projects` | signed in | Create `{name, description, visibility}`; you become owner |
| `PATCH /api/v1/projects/{id}` | owner | Rename, describe, change visibility |
| `DELETE /api/v1/projects/{id}` | owner | Archive: hidden from everyone, files kept |
| `GET /api/v1/projects/{id}/members` | any member | People and roles |
| `POST /api/v1/projects/{id}/members` | owner | Add `{email, role}` (same organization) |
| `PATCH /api/v1/projects/{id}/members/{userId}` | owner | Change role |
| `DELETE /api/v1/projects/{id}/members/{userId}` | owner | Remove (not the owner) |
| `GET /api/v1/org/people` | signed in | Name and email of people in your organization, for sharing |

## Phase 2 status (2026-11-30): built and tested locally

- **Jobs** (`src-tauri/src/server/jobs.rs`) live in Postgres, and the server is the only writer.
  - Duplicate sources keep their place in the queue.
  - Reordering and pausing work per project.
  - Only one job runs at a time per project.
  - A running job sees a cancel request through its heartbeat.
  - A job whose worker stops sending heartbeats for 5 minutes goes back to the queue.
- **Worker** (`src/worker/ingest-worker.ts`, bundled with `vite.worker.config.ts`) runs the app's own `autoIngest` under Node.
  - It authenticates with `LLM_WIKI_WORKER_TOKEN` and acts as the user who queued the job, so the path guard applies that user's access.
  - Model calls go through the server proxy; keys stay on the server.
- **Browser:** the server build swaps `@/lib/ingest-queue` for `src/web/server-ingest-queue.ts`, which has the same functions. The activity panel shows the server queue, with live updates through `ingest-queue-changed` events.

Verified with no browser open: the server built 10 wiki pages from an uploaded policy document in 80 seconds, and indexed 9 passages. A second user's browser showed another user's job progressing live.

**Run locally:** `scripts/run-local-server.sh` and `scripts/run-local-worker.sh`.
**Docker:** the `worker` service in `docker-compose.server.yml` (scale with `--scale worker=N`).
**Google Cloud:** the `worker` container in `deploy/gcp`, with the token in Secret Manager.

**Known gaps:**
- Viewers still see Pause and Cancel buttons; the server refuses those actions for them.
- Each job uses the queuing user's settings (output language and so on); there are no per-project model settings yet.

## Phase 3 status (2026-11-30): built and tested locally

**Storage** (`src-tauri/src/server/storage.rs`):
- Durable files live in an object store, content-addressed by SHA-256: Cloud Storage via `gs://bucket/prefix` or a folder via `local:/path`.
- A Postgres manifest (`llmwiki_files`, `llmwiki_file_versions`, `llmwiki_file_roots`) records each file's current version and its full history, with authors.
- Durable means raw sources, wiki pages, figures, `schema.md`, `purpose.md` and the project id. Derived data (`.llm-wiki/…`, `.cache`, uploads in progress) is rebuilt locally. Each person's chats are durable too (see "Personal chats" below).

**Sync:**
- Before a command touches a project, the instance pulls changes since its last sequence number.
- After a command that writes, it uploads whatever changed. Unchanged files are recognised by size and time, so a missed upload is retried on the next write.
- A project the store has never seen is adopted once.

**Also moved off the instance:**
- Per-user settings, into `llmwiki_user_settings` in Postgres.
- Live events, through Postgres `LISTEN/NOTIFY` (`llmwiki_events`), when storage is on.

**History API:** `GET /api/v1/file/versions?path=…` lists versions, and adding `&version=N` returns that version's bytes.

**Verified:**
- An empty disk restored all 52 wiki pages across 8 projects byte-for-byte identical, and settings were intact.
- With two instances sharing a database and store, an event raised on instance A reached a user long-polling instance B within about a second.
- Page edits become versions, and old versions can be read back.

**Configuration:**
- `LLM_WIKI_STORAGE`.
- On Google Cloud, `deploy/gcp` sets `gs://<project>-llm-wiki/store`; the VM's service account already has access to the bucket.

**Known gaps:**
- Concurrent edits of the same page are last-write-wins; both versions are kept in history. There is no conflict prompt yet.
- The LanceDB wiki-embedding store (`.llm-wiki/…`) is per instance and is rebuilt by re-embedding. The source passage index in Postgres is shared.
- Agent chat sessions are kept per instance. The browser sends the conversation history with each turn, so this only affects resuming after a switch.
- There is no history browser in the UI yet.

## Phase 4 status (2026-11-30): first part built and tested

**Built** (`src-tauri/src/server/admin.rs`, `src/web/admin-console.tsx`):
- **Invitations:**
  - An admin creates a one-time link (14 days, member or admin) and sends it themselves.
  - `/invite/<token>` lets the person choose a name and password, and signs them in.
  - Invitations can be listed and revoked.
- **Admin console** (account menu → Admin console):
  - **People:** role, last active and projects owned. Admins can change roles, deactivate (signs the person out and blocks sign-in and API keys) and reactivate, and reset passwords.
  - **Invitations.**
  - **Activity:** the audit log.
  - **Usage:** people, recently active people, projects, and imports with failures.
  - Safeguards: the organization always keeps an admin, and admins cannot deactivate themselves.
- **Activity log** (`llmwiki_activity`) records:
  - sign-ins;
  - project create, change and archive;
  - sharing, role changes and leaving;
  - uploads;
  - imports queued, done (with page counts), failed and cancelled;
  - page edits;
  - invitations and people changes.

  Project members see their project's feed (projects home → Activity). Admins see the organization audit. Entries from private projects the admin cannot open are shown without names or files.

**Verified in the browser:** the admin created an invite in the console; the invitee opened the link, set a password and landed signed in on the projects home, seeing only organization-wide projects. Through the API, the new user's actions appeared in their project feed and in the admin audit, and a member was refused the audit log.

**Second part, also built** (`src-tauri/src/server/collab.rs`, `src/web/collab.tsx`):
- **Comments on wiki pages:**
  - Anyone who can read the project may comment (viewers included).
  - Authors and editors resolve or reopen comments; authors and the owner delete them.
  - A comments bar is pinned under each wiki page, and updates live when someone comments.
- **Notifications:**
  - Someone shared a project with you.
  - Someone commented on a page you discussed, or in your project.
  - An import you queued finished or failed.
  - Someone accepted your invitation.

  They show on a bell with an unread count, pushed live through the `notification` event. Your own actions never notify you.
- **Page history:** the app's existing file-history screen now reads durable storage versions when `LLM_WIKI_STORAGE` is set. Each saved version is listed with its author, and restoring writes a new version. Viewers cannot restore.
- **Account chip:** now an initials badge next to the bell, so it does not cover page controls.

**Verified in the browser:** Meera saw the unread bell and read Ravi's comment. She opened the page's comments bar and posted a comment, which reached Ravi as a notification. Through the API, a viewer was refused a restore, and the share and comment notifications reached exactly the right people.

## Personal chats (2026-12-01)

- Chats are each person's own. The app still saves `.llm-wiki/conversations.json`, `.llm-wiki/chat-preferences.json` and `.llm-wiki/chats/<id>.json`; the server's bridge rewrites those paths to `.llm-wiki/users/<user id>/…` for whoever is signed in (`personal_chat_path` in `server/bridge.rs`). The desktop app is unchanged.
- Nobody can read, list or download another person's folder, or the `users` folder itself, through the bridge or the file routes; `..` tricks are normalised first.
- Viewers can save their own chats; the rest of the project stays read-only for them.
- The chat files are durable: synced to the object store and restored like wiki pages.
- Chats saved before this change sat in one shared folder. The project's owner (an org admin, for org-wide workspaces) takes them over the first time they open the project's chats.
- Fixed with it: after a write, the sync now also records files that were deleted (it used to see only files that still existed, so a restore could bring deleted pages and chats back).

## Agents and the MCP server on the hosted app (2026-12-01)

- The desktop app's project API for agents (`/api/v1/projects/…`: projects, files, search, source search, graph, knowledge graph, source index and history, reviews, memories, chat, page write and embed) is now shared code (`route_projects` and the `ApiHost` trait in `api_server.rs`). The hosted server serves it at `/api/v1/agent/…` for the signed-in person (`server/agent_api.rs`).
- People create and revoke their own `lwk_` keys in the web app (account badge → API keys for agents). Keys are managed only from a signed-in browser, so a leaked key cannot mint more. Requests with a key skip the browser-only origin check.
- On the server, agents see only projects the person can open, write only as owner or editor, and memories are pinned to the person.
- The llm-wiki MCP server picks the server's routes when its token is an `lwk_` key. Claude Desktop and Claude Code on this machine now point at the local server (`http://127.0.0.1:8080`) with an admin key labelled "Claude (MCP)"; the previous settings are kept beside each config as `*.before-hosted-mcp`.
- Not served on the server: streaming chat (the MCP server does not use it) and the desktop's `/admin` and tenant routes.

**Still not built in phase 4:**
- Google sign-in (needs an OAuth client in your Google Cloud project).
- Email delivery of invitations and notifications (needs SMTP or an email service).
- Groups.
