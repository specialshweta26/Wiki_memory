//! Multi-user foundation for the hosted version: organizations, users,
//! workspaces (shared or personal), memberships and per-user API keys.
//!
//! A workspace is a project folder, so every existing pipeline (indexing,
//! graph, history, wiki, memory) works per workspace unchanged. A signed-in
//! caller (a `lwk_…` API key) sees only the workspaces it belongs to and
//! only its own memories. Keys are stored as SHA-256 hashes; the plaintext
//! is shown once when issued.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::Client;

use crate::commands::source_index::{active_client, project_write_lock, project_xact_lock};

pub const KEY_PREFIX: &str = "lwk_";

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_orgs (
    id         text        PRIMARY KEY,
    name       text        NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS llmwiki_users (
    id         text        PRIMARY KEY,
    org_id     text        NOT NULL REFERENCES llmwiki_orgs(id) ON DELETE CASCADE,
    email      text        NOT NULL UNIQUE,
    name       text        NOT NULL DEFAULT '',
    role       text        NOT NULL DEFAULT 'member',
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS llmwiki_workspaces (
    id            text        PRIMARY KEY,
    org_id        text        NOT NULL REFERENCES llmwiki_orgs(id) ON DELETE CASCADE,
    name          text        NOT NULL,
    kind          text        NOT NULL,
    owner_user_id text        REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    project_path  text        NOT NULL UNIQUE,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS llmwiki_memberships (
    workspace_id text NOT NULL REFERENCES llmwiki_workspaces(id) ON DELETE CASCADE,
    user_id      text NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    role         text NOT NULL,
    PRIMARY KEY (workspace_id, user_id)
);
-- Deactivated people cannot sign in or use API keys (see server/admin.rs).
ALTER TABLE llmwiki_users ADD COLUMN IF NOT EXISTS disabled_at timestamptz;
ALTER TABLE llmwiki_users ADD COLUMN IF NOT EXISTS last_seen_at timestamptz;
CREATE TABLE IF NOT EXISTS llmwiki_api_keys (
    id           text        PRIMARY KEY,
    user_id      text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    prefix       text        NOT NULL,
    key_hash     text        NOT NULL UNIQUE,
    label        text        NOT NULL DEFAULT '',
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz,
    revoked_at   timestamptz
);
-- What a key may do (see KeyGrant). NULL scopes: full access, as before scopes.
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'personal';
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS scopes text[];
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS project_ids text[] NOT NULL DEFAULT '{}';
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS expires_at timestamptz;
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS rate_per_second double precision;
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS rate_burst double precision;
ALTER TABLE llmwiki_api_keys ADD COLUMN IF NOT EXISTS daily_quota bigint;
-- Requests per key per day (UTC), for usage pages, quotas and billing.
CREATE TABLE IF NOT EXISTS llmwiki_api_usage (
    key_id   text   NOT NULL,
    day      date   NOT NULL,
    requests bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (key_id, day)
);
"#;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    use std::sync::{Mutex, OnceLock};
    static READY: OnceLock<Mutex<std::collections::BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    crate::commands::source_index::ensure_once(&client, "tenancy", SCHEMA_SQL).await.map_err(|err| db("tenancy schema", err))?;
    if let Ok(mut set) = READY.get_or_init(Default::default).lock() {
        set.insert(id);
    }
    Ok(())
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

pub(crate) fn hash_key(key: &str) -> String {
    Sha256::digest(key.trim().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

// ── Types ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Org {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub org_id: String,
    pub email: String,
    pub name: String,
    /// `admin` or `member`.
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub id: String,
    pub org_id: String,
    pub name: String,
    /// `shared` or `personal`.
    pub kind: String,
    pub owner_user_id: Option<String>,
    pub project_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAccess {
    #[serde(flatten)]
    pub workspace: Workspace,
    /// `owner`, `editor` or `viewer`.
    pub role: String,
}

/// The caller behind a tenant API key.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub user: User,
    pub org: Org,
    pub workspaces: Vec<WorkspaceAccess>,
    /// Set when the caller signed in with an API key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<KeyGrant>,
}

/// The permissions that may be given to an API key.
pub const SCOPES: &[&str] = &["memory:read", "memory:write", "knowledge:read", "knowledge:write"];

/// What an API key may do.
///
/// - `kind` `personal`: acts as its owner. `service`: acts for the end users
///   of the owner's product: the `user_id` a caller sends is honoured, and each
///   end user's memory is kept apart (stored as `eu:{owner}:{user_id}`).
/// - `scopes`: `None` is full access (keys made before scopes); otherwise a
///   subset of [`SCOPES`], and the key reaches only the agent API and `/mcp`.
/// - `project_ids`: when not empty, the only projects (workspace ids or
///   project paths) the key can open.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeyGrant {
    pub id: String,
    pub kind: String,
    pub scopes: Option<Vec<String>>,
    pub project_ids: Vec<String>,
}

/// The user id under which a service key's end user's memories are stored.
pub fn end_user_id(owner: &str, end_user: &str) -> String {
    format!("eu:{owner}:{end_user}")
}

impl Identity {
    /// A workspace this caller may read, by workspace id or project path.
    pub fn workspace(&self, id_or_path: &str) -> Option<&WorkspaceAccess> {
        self.workspaces
            .iter()
            .find(|w| w.workspace.id == id_or_path || w.workspace.project_path == id_or_path)
    }

    pub fn personal(&self) -> Option<&WorkspaceAccess> {
        self.workspaces
            .iter()
            .find(|w| w.workspace.kind == "personal" && w.workspace.owner_user_id.as_deref() == Some(self.user.id.as_str()))
    }

    pub fn can_write(&self, id_or_path: &str) -> bool {
        self.workspace(id_or_path).is_some_and(|w| w.role == "owner" || w.role == "editor")
    }

    /// Whether the caller holds `scope` (sessions and full-access keys hold all).
    pub fn allows(&self, scope: &str) -> bool {
        match self.key.as_ref().and_then(|k| k.scopes.as_ref()) {
            None => true,
            Some(scopes) => scopes.iter().any(|s| s == scope || s == "*"),
        }
    }

    /// A key with chosen scopes: it may use only the agent API and `/mcp`.
    pub fn is_scoped_key(&self) -> bool {
        self.key.as_ref().is_some_and(|k| k.scopes.is_some())
    }

    pub fn is_service_key(&self) -> bool {
        self.key.as_ref().is_some_and(|k| k.kind == "service")
    }

    /// Drop the workspaces a project-limited key may not open. Call after
    /// every workspace has been added.
    pub fn apply_key_limits(&mut self) {
        let Some(allowed) = self.key.as_ref().map(|k| k.project_ids.clone()).filter(|p| !p.is_empty()) else { return };
        let norm = |p: &str| p.trim_end_matches('/').to_string();
        self.workspaces.retain(|w| {
            allowed.iter().any(|a| *a == w.workspace.id || norm(a) == norm(&w.workspace.project_path))
        });
    }
}

/// Options for a new API key.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KeyOptions {
    pub label: String,
    /// `personal` (default) or `service`.
    pub kind: String,
    /// `None` or empty: full access.
    pub scopes: Option<Vec<String>>,
    pub project_ids: Vec<String>,
    /// Days until the key stops working; `None`: never.
    pub expires_in_days: Option<i64>,
    pub rate_per_second: Option<f64>,
    pub rate_burst: Option<f64>,
    pub daily_quota: Option<i64>,
}

impl KeyOptions {
    /// Check and tidy the options; `Err` explains what is wrong.
    pub fn validated(mut self) -> Result<Self, String> {
        self.label = self.label.trim().chars().take(80).collect();
        self.kind = match self.kind.trim() {
            "" | "personal" => "personal".into(),
            "service" => "service".into(),
            other => return Err(format!("Unknown key kind '{other}' (personal or service)")),
        };
        if let Some(scopes) = &mut self.scopes {
            scopes.iter_mut().for_each(|s| *s = s.trim().to_string());
            scopes.retain(|s| !s.is_empty());
            scopes.sort();
            scopes.dedup();
            if let Some(bad) = scopes.iter().find(|s| !SCOPES.contains(&s.as_str()) && *s != "*") {
                return Err(format!("Unknown scope '{bad}' (use {})", SCOPES.join(", ")));
            }
            if scopes.is_empty() || scopes.iter().any(|s| s == "*") {
                self.scopes = None;
            }
        }
        self.project_ids.iter_mut().for_each(|p| *p = p.trim().to_string());
        self.project_ids.retain(|p| !p.is_empty());
        if self.expires_in_days.is_some_and(|d| !(1..=3650).contains(&d)) {
            return Err("expiresInDays must be between 1 and 3650".into());
        }
        if self.rate_per_second.is_some_and(|r| !(r > 0.0 && r <= 10_000.0)) {
            return Err("ratePerSecond must be above 0 and at most 10000".into());
        }
        if self.rate_burst.is_some_and(|r| !(1.0..=100_000.0).contains(&r)) {
            return Err("rateBurst must be between 1 and 100000".into());
        }
        if self.daily_quota.is_some_and(|q| q < 1) {
            return Err("dailyQuota must be at least 1".into());
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IssuedKey {
    pub id: String,
    /// Shown once; only its hash is stored.
    pub key: String,
    pub prefix: String,
}

// ── Administration ──────────────────────────────────────────────────────

pub async fn create_org(name: &str) -> Result<Org, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let org = Org { id: new_id("org"), name: name.trim().to_string() };
    if org.name.is_empty() {
        return Err("organization name is required".to_string());
    }
    client
        .execute("INSERT INTO llmwiki_orgs (id, name) VALUES ($1, $2)", &[&org.id, &org.name])
        .await
        .map_err(|err| db("create organization", err))?;
    Ok(org)
}

/// Folder name shown as the project name in the app.
fn display_folder(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_') { c } else { '-' })
        .collect();
    let cleaned = cleaned.trim().trim_matches('-').to_string();
    if cleaned.is_empty() { "Workspace".to_string() } else { cleaned.chars().take(60).collect() }
}

/// A workspace is a full wiki project (schema.md, wiki/, raw/sources …),
/// created with the app's own project scaffold. `path`'s last component is
/// the project name the app shows.
fn init_project_folder(path: &Path) -> Result<(), String> {
    if path.join("schema.md").exists() {
        return Ok(());
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(format!("invalid workspace folder: {}", path.display()));
    };
    std::fs::create_dir_all(parent).map_err(|err| format!("create {}: {err}", parent.display()))?;
    crate::commands::project::create_project_impl(name.to_string(), parent.to_string_lossy().to_string()).map(|_| ())
}

/// A shared workspace: every current and future member of the org gets
/// `member_role` (`viewer` or `editor`); org admins are editors.
pub async fn create_shared_workspace(org_id: &str, name: &str, project_path: &Path, member_role: &str) -> Result<Workspace, String> {
    let member_role = if member_role == "editor" { "editor" } else { "viewer" };
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let project_path = &project_path.join(display_folder(name));
    init_project_folder(project_path)?;
    let workspace = Workspace {
        id: new_id("ws"),
        org_id: org_id.to_string(),
        name: name.trim().to_string(),
        kind: "shared".to_string(),
        owner_user_id: None,
        project_path: project_path.to_string_lossy().to_string(),
    };
    let _guard = project_write_lock("tenancy").await;
    client
        .execute(
            "INSERT INTO llmwiki_workspaces (id, org_id, name, kind, project_path) VALUES ($1,$2,$3,'shared',$4)",
            &[&workspace.id, &workspace.org_id, &workspace.name, &workspace.project_path],
        )
        .await
        .map_err(|err| db("create workspace", err))?;
    client
        .execute(
            "INSERT INTO llmwiki_memberships (workspace_id, user_id, role) \
             SELECT $1, id, CASE WHEN role = 'admin' THEN 'editor' ELSE $3 END FROM llmwiki_users WHERE org_id = $2 \
             ON CONFLICT DO NOTHING",
            &[&workspace.id, &workspace.org_id, &member_role],
        )
        .await
        .map_err(|err| db("add workspace members", err))?;
    Ok(workspace)
}

/// A user with a personal workspace under `workspaces_root`, joined to every
/// shared workspace of the org.
pub async fn create_user(org_id: &str, email: &str, name: &str, role: &str, workspaces_root: &Path) -> Result<(User, Workspace), String> {
    let email = email.trim().to_lowercase();
    if !email.contains('@') {
        return Err("a valid email is required".to_string());
    }
    let role = if role == "admin" { "admin" } else { "member" };
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let user = User { id: new_id("usr"), org_id: org_id.to_string(), email, name: name.trim().to_string(), role: role.to_string() };
    let personal_path: PathBuf = workspaces_root.join(&user.id).join("Personal");
    init_project_folder(&personal_path)?;
    let personal = Workspace {
        id: new_id("ws"),
        org_id: org_id.to_string(),
        name: if user.name.is_empty() { "Personal".to_string() } else { format!("{} (personal)", user.name) },
        kind: "personal".to_string(),
        owner_user_id: Some(user.id.clone()),
        project_path: personal_path.to_string_lossy().to_string(),
    };
    let _guard = project_write_lock("tenancy").await;
    client.batch_execute("BEGIN").await.map_err(|err| db("create user", err))?;
    if let Err(err) = project_xact_lock(&client, "tenancy").await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result: Result<(), String> = async {
        client
            .execute(
                "INSERT INTO llmwiki_users (id, org_id, email, name, role) VALUES ($1,$2,$3,$4,$5)",
                &[&user.id, &user.org_id, &user.email, &user.name, &user.role],
            )
            .await
            .map_err(|err| db("create user", err))?;
        client
            .execute(
                "INSERT INTO llmwiki_workspaces (id, org_id, name, kind, owner_user_id, project_path) VALUES ($1,$2,$3,'personal',$4,$5)",
                &[&personal.id, &personal.org_id, &personal.name, &user.id, &personal.project_path],
            )
            .await
            .map_err(|err| db("create personal workspace", err))?;
        client
            .execute("INSERT INTO llmwiki_memberships (workspace_id, user_id, role) VALUES ($1,$2,'owner')", &[&personal.id, &user.id])
            .await
            .map_err(|err| db("add owner", err))?;
        // Shared workspaces: admins edit; members get the role other members have
        // (viewer unless the workspace was created for editors).
        client
            .execute(
                "INSERT INTO llmwiki_memberships (workspace_id, user_id, role) \
                 SELECT w.id, $2, CASE WHEN $3 = 'admin' THEN 'editor' ELSE COALESCE( \
                   (SELECT m.role FROM llmwiki_memberships m JOIN llmwiki_users u ON u.id = m.user_id \
                    WHERE m.workspace_id = w.id AND u.role = 'member' LIMIT 1), 'viewer') END \
                 FROM llmwiki_workspaces w WHERE w.org_id = $1 AND w.kind = 'shared' ON CONFLICT DO NOTHING",
                &[&user.org_id, &user.id, &user.role],
            )
            .await
            .map_err(|err| db("join shared workspaces", err))?;
        Ok(())
    }
    .await;
    match result {
        Ok(()) => client.batch_execute("COMMIT").await.map_err(|err| db("create user", err))?,
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(err);
        }
    }
    Ok((user, personal))
}

pub async fn issue_api_key(user_id: &str, label: &str) -> Result<IssuedKey, String> {
    issue_api_key_with(user_id, &KeyOptions { label: label.into(), ..Default::default() }.validated()?).await
}

/// A new key with the given (validated) options.
pub async fn issue_api_key_with(user_id: &str, options: &KeyOptions) -> Result<IssuedKey, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let secret = format!("{KEY_PREFIX}{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let prefix: String = secret.chars().take(12).collect();
    let id = new_id("key");
    let kind = if options.kind.is_empty() { "personal" } else { options.kind.as_str() };
    let days = options.expires_in_days.map(|d| d as f64);
    client
        .execute(
            "INSERT INTO llmwiki_api_keys (id, user_id, prefix, key_hash, label, kind, scopes, project_ids, expires_at, rate_per_second, rate_burst, daily_quota) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8, now() + make_interval(days => $9::float8::int), $10,$11,$12)",
            &[&id, &user_id, &prefix, &hash_key(&secret), &options.label, &kind, &options.scopes, &options.project_ids, &days, &options.rate_per_second, &options.rate_burst, &options.daily_quota],
        )
        .await
        .map_err(|err| db("issue API key", err))?;
    Ok(IssuedKey { id, key: secret, prefix })
}

/// A person's own keys (never the secrets), newest first.
pub async fn list_api_keys(user_id: &str) -> Result<Vec<serde_json::Value>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(
            "SELECT k.id, k.prefix, k.label, k.created_at::text, k.last_used_at::text, k.kind, k.scopes, k.project_ids, \
               k.expires_at::text, k.expires_at IS NOT NULL AND k.expires_at <= now(), k.rate_per_second, k.rate_burst, k.daily_quota, \
               COALESCE((SELECT requests FROM llmwiki_api_usage u WHERE u.key_id = k.id AND u.day = (now() AT TIME ZONE 'utc')::date), 0) \
             FROM llmwiki_api_keys k WHERE k.user_id = $1 AND k.revoked_at IS NULL ORDER BY k.created_at DESC",
            &[&user_id],
        )
        .await
        .map_err(|err| db("list API keys", err))?;
    Ok(rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.get::<_, String>(0),
                "prefix": r.get::<_, String>(1),
                "label": r.get::<_, String>(2),
                "createdAt": r.get::<_, String>(3),
                "lastUsedAt": r.get::<_, Option<String>>(4),
                "kind": r.get::<_, String>(5),
                "scopes": r.get::<_, Option<Vec<String>>>(6),
                "projectIds": r.get::<_, Vec<String>>(7),
                "expiresAt": r.get::<_, Option<String>>(8),
                "expired": r.get::<_, bool>(9),
                "ratePerSecond": r.get::<_, Option<f64>>(10),
                "rateBurst": r.get::<_, Option<f64>>(11),
                "dailyQuota": r.get::<_, Option<i64>>(12),
                "requestsToday": r.get::<_, i64>(13),
            })
        })
        .collect())
}

/// Requests per day for one of a person's keys, the last `days` days.
pub async fn key_usage(user_id: &str, key_id: &str, days: i64) -> Result<Option<Vec<serde_json::Value>>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let owned = client
        .query_opt("SELECT 1 FROM llmwiki_api_keys WHERE id = $1 AND user_id = $2", &[&key_id, &user_id])
        .await
        .map_err(|err| db("key usage", err))?;
    if owned.is_none() {
        return Ok(None);
    }
    let rows = client
        .query(
            "SELECT day::text, requests FROM llmwiki_api_usage WHERE key_id = $1 \
             AND day > (now() AT TIME ZONE 'utc')::date - $2::int ORDER BY day",
            &[&key_id, &(days.clamp(1, 366) as i32)],
        )
        .await
        .map_err(|err| db("key usage", err))?;
    Ok(Some(rows.iter().map(|r| serde_json::json!({ "day": r.get::<_, String>(0), "requests": r.get::<_, i64>(1) })).collect()))
}

/// A key's own request limits, for the rate limiter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyLimits {
    pub rate_per_second: Option<f64>,
    pub rate_burst: Option<f64>,
    pub daily_quota: Option<i64>,
    /// Requests counted today when this was read.
    pub used_today: i64,
}

/// The id and limits of a live key, by its secret; `None` for unknown,
/// revoked or expired keys.
pub async fn key_limits(client: &Client, key: &str) -> Result<Option<(String, KeyLimits)>, String> {
    ensure_schema(client).await?;
    let row = client
        .query_opt(
            "SELECT k.id, k.rate_per_second, k.rate_burst, k.daily_quota, \
               COALESCE((SELECT requests FROM llmwiki_api_usage u WHERE u.key_id = k.id AND u.day = (now() AT TIME ZONE 'utc')::date), 0) \
             FROM llmwiki_api_keys k WHERE k.key_hash = $1 AND k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at > now())",
            &[&hash_key(key)],
        )
        .await
        .map_err(|err| db("key limits", err))?;
    Ok(row.map(|r| {
        (r.get(0), KeyLimits { rate_per_second: r.get(1), rate_burst: r.get(2), daily_quota: r.get(3), used_today: r.get(4) })
    }))
}

/// Add request counts for today, by key id.
pub async fn add_usage(client: &Client, counts: &[(String, i64)]) -> Result<(), String> {
    if counts.is_empty() {
        return Ok(());
    }
    ensure_schema(client).await?;
    let ids: Vec<&str> = counts.iter().map(|(id, _)| id.as_str()).collect();
    let ns: Vec<i64> = counts.iter().map(|(_, n)| *n).collect();
    client
        .execute(
            "INSERT INTO llmwiki_api_usage AS u (key_id, day, requests) \
             SELECT id, (now() AT TIME ZONE 'utc')::date, n FROM unnest($1::text[], $2::bigint[]) AS t(id, n) \
             ON CONFLICT (key_id, day) DO UPDATE SET requests = u.requests + EXCLUDED.requests",
            &[&ids, &ns],
        )
        .await
        .map_err(|err| db("record usage", err))?;
    Ok(())
}

/// Revoke one of a person's own keys.
pub async fn revoke_own_api_key(user_id: &str, key_id: &str) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let n = client
        .execute(
            "UPDATE llmwiki_api_keys SET revoked_at = now() WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
            &[&key_id, &user_id],
        )
        .await
        .map_err(|err| db("revoke API key", err))?;
    Ok(n > 0)
}

pub async fn revoke_api_key(key_id: &str) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let n = client
        .execute("UPDATE llmwiki_api_keys SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL", &[&key_id])
        .await
        .map_err(|err| db("revoke API key", err))?;
    Ok(n > 0)
}

// ── Authentication ──────────────────────────────────────────────────────

/// The identity behind a tenant API key, or `None` for an unknown or
/// revoked key.
pub async fn authenticate(key: &str) -> Result<Option<Identity>, String> {
    let key = key.trim();
    if !key.starts_with(KEY_PREFIX) {
        return Ok(None);
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let Some(row) = client
        .query_opt(
            // `last_used_at` is refreshed at most once a minute: stamping it
            // on every request made all of a key's requests queue on its row.
            "WITH touch AS (UPDATE llmwiki_api_keys SET last_used_at = now() WHERE key_hash = $1 AND revoked_at IS NULL \
               AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')) \
             SELECT u.id, u.org_id, u.email, u.name, u.role, o.name, k.id, k.kind, k.scopes, k.project_ids FROM llmwiki_api_keys k \
             JOIN llmwiki_users u ON u.id = k.user_id JOIN llmwiki_orgs o ON o.id = u.org_id \
             WHERE k.key_hash = $1 AND k.revoked_at IS NULL AND u.disabled_at IS NULL \
               AND (k.expires_at IS NULL OR k.expires_at > now())",
            &[&hash_key(key)],
        )
        .await
        .map_err(|err| db("authenticate", err))?
    else {
        return Ok(None);
    };
    let user = User { id: row.get(0), org_id: row.get(1), email: row.get(2), name: row.get(3), role: row.get(4) };
    let org = Org { id: user.org_id.clone(), name: row.get(5) };
    let key = KeyGrant { id: row.get(6), kind: row.get(7), scopes: row.get(8), project_ids: row.get(9) };
    let workspaces = workspaces_for(&client, &user.id).await?;
    let mut identity = Identity { user, org, workspaces, key: Some(key) };
    identity.apply_key_limits();
    Ok(Some(identity))
}

/// The identity of a user by id (sessions), or `None` if the user is gone.
pub async fn identity_for_user(user_id: &str) -> Result<Option<Identity>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let Some(row) = client
        .query_opt(
            "SELECT u.id, u.org_id, u.email, u.name, u.role, o.name FROM llmwiki_users u JOIN llmwiki_orgs o ON o.id = u.org_id WHERE u.id = $1",
            &[&user_id],
        )
        .await
        .map_err(|err| db("identity", err))?
    else {
        return Ok(None);
    };
    let user = User { id: row.get(0), org_id: row.get(1), email: row.get(2), name: row.get(3), role: row.get(4) };
    let org = Org { id: user.org_id.clone(), name: row.get(5) };
    let workspaces = workspaces_for(&client, &user.id).await?;
    Ok(Some(Identity { user, org, workspaces, key: None }))
}

pub(crate) async fn schema_ready() -> Result<crate::commands::source_index::Db, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    Ok(client)
}

async fn workspaces_for(client: &Client, user_id: &str) -> Result<Vec<WorkspaceAccess>, String> {
    let rows = client
        .query(
            "SELECT w.id, w.org_id, w.name, w.kind, w.owner_user_id, w.project_path, m.role \
             FROM llmwiki_memberships m JOIN llmwiki_workspaces w ON w.id = m.workspace_id \
             WHERE m.user_id = $1 ORDER BY w.kind DESC, w.name",
            &[&user_id],
        )
        .await
        .map_err(|err| db("workspace lookup", err))?;
    Ok(rows
        .iter()
        .map(|row| WorkspaceAccess {
            workspace: Workspace {
                id: row.get(0),
                org_id: row.get(1),
                name: row.get(2),
                kind: row.get(3),
                owner_user_id: row.get(4),
                project_path: row.get(5),
            },
            role: row.get(6),
        })
        .collect())
}

/// Delete a user and everything personal to them: personal workspace rows
/// and folder, memories, API keys. Shared workspaces are untouched.
pub async fn delete_user(user_id: &str) -> Result<(), String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let personal = client
        .query(
            "SELECT project_path FROM llmwiki_workspaces WHERE kind = 'personal' AND owner_user_id = $1",
            &[&user_id],
        )
        .await
        .map_err(|err| db("delete user", err))?;
    for row in &personal {
        let path: String = row.get(0);
        let scope = crate::commands::memory::MemoryScope::default();
        let _ = crate::commands::memory::delete_all(&path, &scope).await;
        purge_project_index(&client, &path).await?;
        let _ = std::fs::remove_dir_all(&path);
        if let Some(parent) = Path::new(&path).parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    // Memories this user created in shared workspaces.
    let shared: Vec<String> = client
        .query("SELECT project_path FROM llmwiki_workspaces w JOIN llmwiki_users u ON u.org_id = w.org_id WHERE u.id = $1 AND w.kind = 'shared'", &[&user_id])
        .await
        .map_err(|err| db("delete user", err))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    for path in shared {
        let scope = crate::commands::memory::MemoryScope { user_id: user_id.to_string(), ..Default::default() };
        let _ = crate::commands::memory::delete_all(&path, &scope).await;
    }
    client
        .execute("DELETE FROM llmwiki_users WHERE id = $1", &[&user_id])
        .await
        .map_err(|err| db("delete user", err))?;
    Ok(())
}

/// Remove a project's passages, history, revisions and documents.
async fn purge_project_index(client: &Client, project_path: &str) -> Result<(), String> {
    let key = crate::commands::source_index::project_key(project_path);
    for table in ["llmwiki_source_chunks", "llmwiki_source_chunks_history", "llmwiki_source_revisions", "llmwiki_source_documents"] {
        let exists: Option<String> = client
            .query_one(&format!("SELECT to_regclass('{table}')::text"), &[])
            .await
            .map_err(|err| db("purge index", err))?
            .get(0);
        if exists.is_some() {
            client
                .execute(&format!("DELETE FROM {table} WHERE project_key = $1"), &[&key])
                .await
                .map_err(|err| db("purge index", err))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::source_index::{set_active_config, SourceIndexConfig};

    #[test]
    fn keys_hash_stably_and_ignore_whitespace() {
        assert_eq!(hash_key("lwk_abc"), hash_key(" lwk_abc \n"));
        assert_ne!(hash_key("lwk_abc"), hash_key("lwk_abd"));
        assert_eq!(hash_key("x").len(), 64);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn org_users_workspaces_and_keys() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join(format!("llm-wiki-tenancy-{}", uuid::Uuid::new_v4()));
        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let org = create_org("Northstar").await.unwrap();
        let shared = create_shared_workspace(&org.id, "Company policies", &root.join("shared"), "viewer").await.unwrap();
        let (asha, asha_home) = create_user(&org.id, &format!("asha-{suffix}@example.com"), "Asha", "admin", &root.join("users")).await.unwrap();
        let (ravi, ravi_home) = create_user(&org.id, &format!("ravi-{suffix}@example.com"), "Ravi", "member", &root.join("users")).await.unwrap();
        assert!(Path::new(&asha_home.project_path).join("raw/sources").is_dir());

        let key = issue_api_key(&ravi.id, "laptop").await.unwrap();
        assert!(key.key.starts_with(KEY_PREFIX) && key.key.len() > 60);
        let me = authenticate(&key.key).await.unwrap().expect("valid key");
        assert_eq!(me.user.id, ravi.id);
        assert_eq!(me.personal().unwrap().workspace.id, ravi_home.id);
        assert_eq!(me.workspace(&shared.id).unwrap().role, "viewer");
        assert!(!me.can_write(&shared.id), "members read shared workspaces");
        assert!(me.can_write(&ravi_home.project_path));
        assert!(me.workspace(&asha_home.id).is_none(), "another user's personal workspace is invisible");

        let admin_key = issue_api_key(&asha.id, "").await.unwrap();
        let admin = authenticate(&admin_key.key).await.unwrap().unwrap();
        assert!(admin.can_write(&shared.id), "admins edit shared workspaces");

        // A service key limited to one scope and one project, with a quota.
        let options = KeyOptions {
            label: " product ".into(),
            kind: "service".into(),
            scopes: Some(vec!["memory:read".into(), " memory:read".into()]),
            project_ids: vec![ravi_home.id.clone()],
            expires_in_days: Some(1),
            daily_quota: Some(5),
            ..Default::default()
        }
        .validated()
        .unwrap();
        assert_eq!((options.label.as_str(), options.scopes.clone()), ("product", Some(vec!["memory:read".to_string()])));
        let svc = issue_api_key_with(&ravi.id, &options).await.unwrap();
        let caller = authenticate(&svc.key).await.unwrap().expect("valid service key");
        assert!(caller.is_service_key() && caller.is_scoped_key());
        assert!(caller.allows("memory:read") && !caller.allows("memory:write") && !caller.allows("knowledge:read"));
        assert_eq!(caller.workspaces.len(), 1, "limited to one project");
        assert!(caller.workspace(&shared.id).is_none());
        assert!(me.allows("knowledge:write") && !me.is_scoped_key(), "keys made without scopes keep full access");
        let client = active_client().await.unwrap();
        let (id, limits) = key_limits(&client, &svc.key).await.unwrap().expect("live key");
        assert_eq!((id.as_str(), limits.daily_quota, limits.used_today), (svc.id.as_str(), Some(5), 0));
        add_usage(&client, &[(svc.id.clone(), 3)]).await.unwrap();
        add_usage(&client, &[(svc.id.clone(), 1)]).await.unwrap();
        assert_eq!(key_limits(&client, &svc.key).await.unwrap().unwrap().1.used_today, 4);
        let usage = key_usage(&ravi.id, &svc.id, 30).await.unwrap().unwrap();
        assert_eq!(usage.last().unwrap()["requests"], 4);
        assert!(key_usage(&asha.id, &svc.id, 30).await.unwrap().is_none(), "only the owner sees a key's usage");
        let listed = list_api_keys(&ravi.id).await.unwrap();
        let row = listed.iter().find(|k| k["id"] == svc.id.as_str()).unwrap();
        assert_eq!((row["kind"].as_str(), row["requestsToday"].as_i64(), row["expired"].as_bool()), (Some("service"), Some(4), Some(false)));
        client.execute("UPDATE llmwiki_api_keys SET expires_at = now() - interval '1 second' WHERE id = $1", &[&svc.id]).await.unwrap();
        assert!(authenticate(&svc.key).await.unwrap().is_none(), "expired keys stop working");
        assert!(key_limits(&client, &svc.key).await.unwrap().is_none());
        drop(client);
        for bad in [
            KeyOptions { kind: "robot".into(), ..Default::default() },
            KeyOptions { scopes: Some(vec!["admin".into()]), ..Default::default() },
            KeyOptions { expires_in_days: Some(0), ..Default::default() },
            KeyOptions { rate_per_second: Some(0.0), ..Default::default() },
        ] {
            assert!(bad.validated().is_err());
        }
        assert_eq!(KeyOptions { scopes: Some(vec![]), ..Default::default() }.validated().unwrap().scopes, None, "no scopes chosen: full access");

        assert!(authenticate("lwk_wrong").await.unwrap().is_none());
        assert!(authenticate("not-a-tenant-key").await.unwrap().is_none());
        assert!(revoke_api_key(&key.id).await.unwrap());
        assert!(authenticate(&key.key).await.unwrap().is_none(), "revoked keys stop working");

        // A workspace created later is joined by existing members.
        let later = create_shared_workspace(&org.id, "Product docs", &root.join("product"), "editor").await.unwrap();
        let fresh = issue_api_key(&ravi.id, "").await.unwrap();
        let me = authenticate(&fresh.key).await.unwrap().unwrap();
        assert_eq!(me.workspace(&later.id).unwrap().role, "editor");

        delete_user(&ravi.id).await.unwrap();
        assert!(!Path::new(&ravi_home.project_path).exists(), "personal folder removed");
        assert!(authenticate(&fresh.key).await.unwrap().is_none());
        delete_user(&asha.id).await.unwrap();
        let client = active_client().await.unwrap();
        client.execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org.id]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }
}
