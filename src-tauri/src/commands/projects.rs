//! Projects for the hosted app: the unit people create, share and work in.
//! A project has an owner, members with roles (owner / editor / viewer), and
//! a visibility: `private` (members only), `shared` (named people) or `org`
//! (everyone in the organization can read). Storage is still one folder per
//! project on the server; callers never see or choose it.
//! See plans/multi-user-collaboration.md.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::commands::tenancy::{self, Identity, Workspace, WorkspaceAccess};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_projects (
    id            text        PRIMARY KEY,
    org_id        text        NOT NULL REFERENCES llmwiki_orgs(id) ON DELETE CASCADE,
    name          text        NOT NULL,
    description   text        NOT NULL DEFAULT '',
    visibility    text        NOT NULL DEFAULT 'private',
    owner_user_id text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    storage_path  text        NOT NULL UNIQUE,
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    archived_at   timestamptz
);
CREATE INDEX IF NOT EXISTS llmwiki_projects_org ON llmwiki_projects (org_id) WHERE archived_at IS NULL;
CREATE TABLE IF NOT EXISTS llmwiki_project_members (
    project_id text        NOT NULL REFERENCES llmwiki_projects(id) ON DELETE CASCADE,
    user_id    text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    role       text        NOT NULL,
    added_by   text,
    added_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, user_id)
);
CREATE INDEX IF NOT EXISTS llmwiki_project_members_user ON llmwiki_project_members (user_id);
"#;

pub const VISIBILITIES: &[&str] = &["private", "shared", "org"];
pub const ROLES: &[&str] = &["owner", "editor", "viewer"];

async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = tenancy::schema_ready().await?;
    crate::commands::source_index::ensure_once(&client, "projects", SCHEMA_SQL).await.map_err(|e| format!("projects schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    pub description: String,
    pub visibility: String,
    pub owner: Person,
    /// The caller's role: owner, editor or viewer.
    pub role: String,
    pub members: i64,
    pub created_at: String,
    pub updated_at: String,
    /// Server folder holding the project (used by the app to open it).
    pub path: String,
    /// `project`, or `workspace` for the older shared/personal workspaces.
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    pub id: String,
    pub email: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    #[serde(flatten)]
    pub person: Person,
    pub role: String,
}

fn check_visibility(visibility: &str) -> Result<(), String> {
    VISIBILITIES
        .contains(&visibility)
        .then_some(())
        .ok_or_else(|| format!("visibility must be one of {}", VISIBILITIES.join(", ")))
}

fn check_role(role: &str) -> Result<(), String> {
    (role == "editor" || role == "viewer")
        .then_some(())
        .ok_or_else(|| "role must be editor or viewer".to_string())
}

fn clean_name(name: &str) -> Result<String, String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("A project needs a name".to_string());
    }
    if name.chars().count() > 80 {
        return Err("Project names are limited to 80 characters".to_string());
    }
    Ok(name)
}

/// Folder name the app shows for the project.
fn folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') { c } else { '-' })
        .collect();
    let cleaned = cleaned.trim().trim_matches('-').to_string();
    if cleaned.is_empty() { "Project".to_string() } else { cleaned.chars().take(60).collect() }
}

const SELECT: &str = "SELECT p.id, p.name, p.description, p.visibility, o.id, o.email, o.name, \
    COALESCE(m.role, CASE WHEN p.visibility = 'org' THEN 'viewer' END) AS role, \
    (SELECT count(*) FROM llmwiki_project_members x WHERE x.project_id = p.id), \
    to_char(p.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
    to_char(p.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), p.storage_path \
    FROM llmwiki_projects p JOIN llmwiki_users o ON o.id = p.owner_user_id \
    LEFT JOIN llmwiki_project_members m ON m.project_id = p.id AND m.user_id = $1";

fn row_to_project(row: &tokio_postgres::Row) -> Project {
    Project {
        id: row.get(0),
        name: row.get(1),
        description: row.get(2),
        visibility: row.get(3),
        owner: Person { id: row.get(4), email: row.get(5), name: row.get(6) },
        role: row.get(7),
        members: row.get(8),
        created_at: row.get(9),
        updated_at: row.get(10),
        path: row.get(11),
        kind: "project".to_string(),
    }
}

/// Projects the user can open, newest first.
pub async fn list_for(identity: &Identity) -> Result<Vec<Project>, String> {
    let client = client().await?;
    let rows = client
        .query(
            &format!(
                "{SELECT} WHERE p.org_id = $2 AND p.archived_at IS NULL \
                 AND (m.user_id IS NOT NULL OR p.visibility = 'org') ORDER BY p.updated_at DESC"
            ),
            &[&identity.user.id, &identity.org.id],
        )
        .await
        .map_err(|e| db("project list", e))?;
    Ok(rows.iter().map(row_to_project).collect())
}

/// One project, if the user can open it.
pub async fn get_for(identity: &Identity, project_id: &str) -> Result<Option<Project>, String> {
    let client = client().await?;
    let row = client
        .query_opt(
            &format!(
                "{SELECT} WHERE p.id = $2 AND p.org_id = $3 AND p.archived_at IS NULL \
                 AND (m.user_id IS NOT NULL OR p.visibility = 'org')"
            ),
            &[&identity.user.id, &project_id, &identity.org.id],
        )
        .await
        .map_err(|e| db("project lookup", e))?;
    Ok(row.as_ref().map(row_to_project))
}

async fn require_owner(identity: &Identity, project_id: &str) -> Result<Project, String> {
    match get_for(identity, project_id).await? {
        Some(p) if p.role == "owner" => Ok(p),
        Some(_) => Err("Only the project owner can do this".to_string()),
        None => Err(format!("Unknown project: {project_id}")),
    }
}

/// Create a project owned by the caller, with its wiki folder.
pub async fn create(identity: &Identity, name: &str, description: &str, visibility: &str, projects_root: &Path) -> Result<Project, String> {
    let name = clean_name(name)?;
    check_visibility(visibility)?;
    let id = format!("prj_{}", uuid::Uuid::new_v4().simple());
    let parent: PathBuf = projects_root.join(&id);
    std::fs::create_dir_all(&parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let created = crate::commands::project::create_project_impl(folder_name(&name), parent.to_string_lossy().to_string())?;
    // The app identifies a project by .llm-wiki/project.json; use the same id.
    let identity_dir = Path::new(&created.path).join(".llm-wiki");
    std::fs::create_dir_all(&identity_dir).map_err(|e| format!("create {}: {e}", identity_dir.display()))?;
    let stamp = chrono::Utc::now().timestamp_millis();
    std::fs::write(identity_dir.join("project.json"), format!("{{\n  \"id\": \"{id}\",\n  \"createdAt\": {stamp}\n}}"))
        .map_err(|e| format!("write project identity: {e}"))?;
    let client = client().await?;
    client
        .execute(
            "INSERT INTO llmwiki_projects (id, org_id, name, description, visibility, owner_user_id, storage_path) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            &[&id, &identity.org.id, &name, &description.trim(), &visibility, &identity.user.id, &created.path],
        )
        .await
        .map_err(|e| db("create project", e))?;
    client
        .execute(
            "INSERT INTO llmwiki_project_members (project_id, user_id, role, added_by) VALUES ($1,$2,'owner',$2)",
            &[&id, &identity.user.id],
        )
        .await
        .map_err(|e| db("create project", e))?;
    get_for(identity, &id).await?.ok_or_else(|| "project vanished after creation".to_string())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectUpdate {
    pub name: Option<String>,
    pub description: Option<String>,
    pub visibility: Option<String>,
}

pub async fn update(identity: &Identity, project_id: &str, change: ProjectUpdate) -> Result<Project, String> {
    require_owner(identity, project_id).await?;
    let client = client().await?;
    if let Some(name) = change.name {
        let name = clean_name(&name)?;
        client
            .execute("UPDATE llmwiki_projects SET name = $2, updated_at = now() WHERE id = $1", &[&project_id, &name])
            .await
            .map_err(|e| db("rename project", e))?;
    }
    if let Some(description) = change.description {
        client
            .execute("UPDATE llmwiki_projects SET description = $2, updated_at = now() WHERE id = $1", &[&project_id, &description.trim()])
            .await
            .map_err(|e| db("describe project", e))?;
    }
    if let Some(visibility) = change.visibility {
        check_visibility(&visibility)?;
        client
            .execute("UPDATE llmwiki_projects SET visibility = $2, updated_at = now() WHERE id = $1", &[&project_id, &visibility])
            .await
            .map_err(|e| db("change visibility", e))?;
    }
    get_for(identity, project_id).await?.ok_or_else(|| format!("Unknown project: {project_id}"))
}

/// Archive: hidden from everyone; the folder and index are kept.
pub async fn archive(identity: &Identity, project_id: &str) -> Result<(), String> {
    require_owner(identity, project_id).await?;
    client()
        .await?
        .execute("UPDATE llmwiki_projects SET archived_at = now() WHERE id = $1", &[&project_id])
        .await
        .map_err(|e| db("archive project", e))?;
    Ok(())
}

pub async fn members(identity: &Identity, project_id: &str) -> Result<Vec<Member>, String> {
    if get_for(identity, project_id).await?.is_none() {
        return Err(format!("Unknown project: {project_id}"));
    }
    let rows = client()
        .await?
        .query(
            "SELECT u.id, u.email, u.name, m.role FROM llmwiki_project_members m JOIN llmwiki_users u ON u.id = m.user_id \
             WHERE m.project_id = $1 ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, u.email",
            &[&project_id],
        )
        .await
        .map_err(|e| db("member list", e))?;
    Ok(rows
        .iter()
        .map(|r| Member { person: Person { id: r.get(0), email: r.get(1), name: r.get(2) }, role: r.get(3) })
        .collect())
}

/// Add someone from the same organization (or change their role).
pub async fn add_member(identity: &Identity, project_id: &str, email: &str, role: &str) -> Result<Member, String> {
    check_role(role)?;
    require_owner(identity, project_id).await?;
    let client = client().await?;
    let person = client
        .query_opt(
            "SELECT id, email, name FROM llmwiki_users WHERE email = $1 AND org_id = $2",
            &[&email.trim().to_lowercase(), &identity.org.id],
        )
        .await
        .map_err(|e| db("member lookup", e))?
        .map(|r| Person { id: r.get(0), email: r.get(1), name: r.get(2) })
        .ok_or_else(|| format!("No one in your organization has the email {}", email.trim()))?;
    if person.id == identity.user.id {
        return Err("You already own this project".to_string());
    }
    client
        .execute(
            "INSERT INTO llmwiki_project_members (project_id, user_id, role, added_by) VALUES ($1,$2,$3,$4) \
             ON CONFLICT (project_id, user_id) DO UPDATE SET role = EXCLUDED.role WHERE llmwiki_project_members.role <> 'owner'",
            &[&project_id, &person.id, &role, &identity.user.id],
        )
        .await
        .map_err(|e| db("add member", e))?;
    client
        .execute("UPDATE llmwiki_projects SET updated_at = now() WHERE id = $1", &[&project_id])
        .await
        .map_err(|e| db("add member", e))?;
    Ok(Member { person, role: role.to_string() })
}

pub async fn set_member_role(identity: &Identity, project_id: &str, user_id: &str, role: &str) -> Result<(), String> {
    check_role(role)?;
    require_owner(identity, project_id).await?;
    let n = client()
        .await?
        .execute(
            "UPDATE llmwiki_project_members SET role = $3 WHERE project_id = $1 AND user_id = $2 AND role <> 'owner'",
            &[&project_id, &user_id, &role],
        )
        .await
        .map_err(|e| db("change role", e))?;
    (n > 0).then_some(()).ok_or_else(|| "That person is not a member, or is the owner".to_string())
}

/// Remove a member. Owners remove others; anyone may leave a project they
/// don't own.
pub async fn remove_member(identity: &Identity, project_id: &str, user_id: &str) -> Result<(), String> {
    if user_id != identity.user.id {
        require_owner(identity, project_id).await?;
    }
    let n = client()
        .await?
        .execute(
            "DELETE FROM llmwiki_project_members WHERE project_id = $1 AND user_id = $2 AND role <> 'owner'",
            &[&project_id, &user_id],
        )
        .await
        .map_err(|e| db("remove member", e))?;
    (n > 0).then_some(()).ok_or_else(|| "That person is not a member, or is the owner".to_string())
}

/// People in the caller's organization, for the share dialog.
pub async fn org_people(identity: &Identity) -> Result<Vec<Person>, String> {
    let rows = client()
        .await?
        .query("SELECT id, email, name FROM llmwiki_users WHERE org_id = $1 ORDER BY name, email", &[&identity.org.id])
        .await
        .map_err(|e| db("people list", e))?;
    Ok(rows.iter().map(|r| Person { id: r.get(0), email: r.get(1), name: r.get(2) }).collect())
}

/// Older shared and personal workspaces, listed alongside projects.
pub fn workspace_projects(identity: &Identity) -> Vec<Project> {
    identity
        .workspaces
        .iter()
        .filter(|w| w.workspace.kind == "shared" || w.workspace.kind == "personal")
        .map(|w| Project {
            id: w.workspace.id.clone(),
            name: if w.workspace.kind == "personal" { "Personal".to_string() } else { w.workspace.name.clone() },
            description: String::new(),
            visibility: if w.workspace.kind == "personal" { "private".into() } else { "org".into() },
            owner: Person { id: w.workspace.owner_user_id.clone().unwrap_or_default(), email: String::new(), name: String::new() },
            role: w.role.clone(),
            members: 0,
            created_at: String::new(),
            updated_at: String::new(),
            path: w.workspace.project_path.clone(),
            kind: "workspace".to_string(),
        })
        .collect()
}

/// Projects as path-guard entries, so every file operation inside a
/// project is allowed by the caller's role in it.
pub async fn access_entries(identity: &Identity) -> Result<Vec<WorkspaceAccess>, String> {
    Ok(list_for(identity)
        .await?
        .into_iter()
        .map(|p| WorkspaceAccess {
            workspace: Workspace {
                id: p.id,
                org_id: identity.org.id.clone(),
                name: p.name,
                kind: "project".to_string(),
                owner_user_id: Some(p.owner.id),
                project_path: p.path,
            },
            role: p.role,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        assert!(clean_name("  ").is_err());
        assert_eq!(clean_name("  Exam   notes ").unwrap(), "Exam notes");
        assert!(check_visibility("public").is_err());
        assert!(check_role("owner").is_err(), "ownership is not granted by sharing");
        assert_eq!(folder_name("Q4 / Pricing: draft"), "Q4 - Pricing- draft");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn projects_sharing_and_access() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join(format!("llm-wiki-projects-{}", uuid::Uuid::new_v4()));
        let s = uuid::Uuid::new_v4().simple().to_string();
        let org = tenancy::create_org("Acme").await.unwrap();
        let (asha, _) = tenancy::create_user(&org.id, &format!("asha-{s}@x.com"), "Asha", "member", &root.join("users")).await.unwrap();
        let (ravi, _) = tenancy::create_user(&org.id, &format!("ravi-{s}@x.com"), "Ravi", "member", &root.join("users")).await.unwrap();
        let (meera, _) = tenancy::create_user(&org.id, &format!("meera-{s}@x.com"), "Meera", "admin", &root.join("users")).await.unwrap();
        let other_org = tenancy::create_org("Other").await.unwrap();
        let (eve, _) = tenancy::create_user(&other_org.id, &format!("eve-{s}@x.com"), "Eve", "member", &root.join("users")).await.unwrap();
        let me = |id: &str| {
            let id = id.to_string();
            async move { tenancy::identity_for_user(&id).await.unwrap().unwrap() }
        };
        let (a, r, m, e) = (me(&asha.id).await, me(&ravi.id).await, me(&meera.id).await, me(&eve.id).await);

        let notes = create(&a, "Exam notes", "BA history", "private", &root.join("projects")).await.unwrap();
        assert_eq!((notes.role.as_str(), notes.members), ("owner", 1));
        assert!(Path::new(&notes.path).join("schema.md").exists(), "a full wiki project");
        let id_file = std::fs::read_to_string(Path::new(&notes.path).join(".llm-wiki/project.json")).unwrap();
        assert!(id_file.contains(&notes.id), "app identity matches the project id");

        assert!(get_for(&r, &notes.id).await.unwrap().is_none(), "private: invisible to others");
        assert!(get_for(&m, &notes.id).await.unwrap().is_none(), "admins do not see private projects");
        assert!(add_member(&r, &notes.id, &a.user.email, "editor").await.is_err(), "only the owner shares");

        add_member(&a, &notes.id, &ravi.email.to_uppercase(), "viewer").await.unwrap();
        assert_eq!(get_for(&r, &notes.id).await.unwrap().unwrap().role, "viewer");
        assert!(add_member(&a, &notes.id, &eve.email, "viewer").await.is_err(), "other organizations cannot be added");
        set_member_role(&a, &notes.id, &ravi.id, "editor").await.unwrap();
        assert_eq!(get_for(&r, &notes.id).await.unwrap().unwrap().role, "editor");
        let access = access_entries(&r).await.unwrap();
        assert!(access.iter().any(|w| w.workspace.project_path == notes.path && w.role == "editor"));
        assert_eq!(members(&r, &notes.id).await.unwrap().len(), 2);

        // Org-visible: everyone in the org reads; other orgs never.
        let handbook = create(&m, "Handbook", "", "org", &root.join("projects")).await.unwrap();
        assert_eq!(get_for(&a, &handbook.id).await.unwrap().unwrap().role, "viewer");
        assert!(get_for(&e, &handbook.id).await.unwrap().is_none());
        assert!(update(&a, &handbook.id, ProjectUpdate { name: Some("Mine".into()), ..Default::default() }).await.is_err());
        let renamed = update(&m, &handbook.id, ProjectUpdate { name: Some("Employee handbook".into()), visibility: Some("shared".into()), ..Default::default() }).await.unwrap();
        assert_eq!(renamed.name, "Employee handbook");
        assert!(get_for(&a, &handbook.id).await.unwrap().is_none(), "no longer org-visible");

        // Leaving, removing, archiving.
        remove_member(&r, &notes.id, &ravi.id).await.unwrap();
        assert!(get_for(&r, &notes.id).await.unwrap().is_none());
        assert!(remove_member(&a, &notes.id, &asha.id).await.is_err(), "the owner cannot be removed");
        archive(&a, &notes.id).await.unwrap();
        assert!(list_for(&a).await.unwrap().iter().all(|p| p.id != notes.id));
        assert!(Path::new(&notes.path).exists(), "archiving keeps the files");

        assert!(org_people(&a).await.unwrap().iter().all(|p| p.email != eve.email));
        for user in [&asha.id, &ravi.id, &meera.id, &eve.id] {
            tenancy::delete_user(user).await.unwrap();
        }
        let client = client().await.unwrap();
        client.execute("DELETE FROM llmwiki_orgs WHERE id = ANY($1)", &[&vec![org.id.clone(), other_org.id.clone()]]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }
}
