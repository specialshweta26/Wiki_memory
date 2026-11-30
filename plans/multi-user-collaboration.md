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
