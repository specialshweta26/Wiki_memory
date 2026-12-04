//! Organization administration for the hosted app (phase 4): invitations,
//! people (roles, deactivation, password resets), usage, and one activity
//! log that serves both project activity feeds and the admin audit log.

use serde::Serialize;
use serde_json::{json, Value};

use crate::commands::tenancy::{self, hash_key, Identity};

pub const INVITE_DAYS: i32 = 14;

const SCHEMA_SQL: &str = r#"
ALTER TABLE llmwiki_users ADD COLUMN IF NOT EXISTS disabled_at timestamptz;
ALTER TABLE llmwiki_users ADD COLUMN IF NOT EXISTS last_seen_at timestamptz;
CREATE TABLE IF NOT EXISTS llmwiki_activity (
    id         bigserial   PRIMARY KEY,
    org_id     text        NOT NULL,
    project_id text,
    user_id    text,
    action     text        NOT NULL,
    target     text        NOT NULL DEFAULT '',
    detail     text        NOT NULL DEFAULT '{}',
    at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_activity_org ON llmwiki_activity (org_id, id DESC);
CREATE INDEX IF NOT EXISTS llmwiki_activity_project ON llmwiki_activity (project_id, id DESC);
CREATE TABLE IF NOT EXISTS llmwiki_invites (
    token_hash  text        PRIMARY KEY,
    org_id      text        NOT NULL REFERENCES llmwiki_orgs(id) ON DELETE CASCADE,
    email       text        NOT NULL,
    role        text        NOT NULL DEFAULT 'member',
    invited_by  text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    expires_at  timestamptz NOT NULL,
    accepted_at timestamptz,
    revoked_at  timestamptz
);
"#;

pub(crate) async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = tenancy::schema_ready().await?;
    crate::commands::source_index::ensure_once(&client, "admin", SCHEMA_SQL).await.map_err(|e| format!("admin schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

const TS: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

// ── Activity ────────────────────────────────────────────────────────────

/// Record something that happened. Never fails the caller: a logging error
/// is printed and dropped.
pub async fn log(org_id: &str, project_id: Option<&str>, user_id: Option<&str>, action: &str, target: &str, detail: Value) {
    let result = async {
        client()
            .await?
            .execute(
                "INSERT INTO llmwiki_activity (org_id, project_id, user_id, action, target, detail) VALUES ($1,$2,$3,$4,$5,$6)",
                &[&org_id, &project_id, &user_id, &action, &target, &detail.to_string()],
            )
            .await
            .map_err(|e| db("activity log", e))
    }
    .await;
    if let Err(e) = result {
        eprintln!("[activity] {action} not recorded: {e}");
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    pub id: i64,
    pub at: String,
    pub action: String,
    pub target: String,
    pub detail: Value,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub user: Option<Value>,
}

fn row_to_activity(r: &tokio_postgres::Row) -> Activity {
    let user_id: Option<String> = r.get(6);
    Activity {
        id: r.get(0),
        at: r.get(1),
        action: r.get(2),
        target: r.get(3),
        detail: serde_json::from_str(r.get::<_, &str>(4)).unwrap_or(Value::Null),
        project_id: r.get(5),
        project_name: r.get(9),
        user: user_id.map(|id| json!({ "id": id, "email": r.get::<_, Option<String>>(7), "name": r.get::<_, Option<String>>(8) })),
    }
}

const ACTIVITY_SELECT: &str = "SELECT a.id, to_char(a.at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), a.action, a.target, a.detail, \
    a.project_id, a.user_id, u.email, u.name, p.name \
    FROM llmwiki_activity a LEFT JOIN llmwiki_users u ON u.id = a.user_id LEFT JOIN llmwiki_projects p ON p.id = a.project_id";

/// A project's activity, newest first (`before` pages back by id).
pub async fn project_activity(project_id: &str, limit: i64, before: Option<i64>) -> Result<Vec<Activity>, String> {
    let rows = client()
        .await?
        .query(
            &format!("{ACTIVITY_SELECT} WHERE a.project_id = $1 AND a.id < $2 ORDER BY a.id DESC LIMIT $3"),
            &[&project_id, &before.unwrap_or(i64::MAX), &limit.clamp(1, 200)],
        )
        .await
        .map_err(|e| db("project activity", e))?;
    Ok(rows.iter().map(row_to_activity).collect())
}

/// Everything in the organization (admins), newest first.
pub async fn org_audit(org_id: &str, limit: i64, before: Option<i64>) -> Result<Vec<Activity>, String> {
    let rows = client()
        .await?
        .query(
            &format!("{ACTIVITY_SELECT} WHERE a.org_id = $1 AND a.id < $2 ORDER BY a.id DESC LIMIT $3"),
            &[&org_id, &before.unwrap_or(i64::MAX), &limit.clamp(1, 500)],
        )
        .await
        .map_err(|e| db("audit log", e))?;
    Ok(rows.iter().map(row_to_activity).collect())
}

// ── Invitations ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Invite {
    pub email: String,
    pub role: String,
    pub created_at: String,
    pub expires_at: String,
    pub invited_by: Option<String>,
    /// Only returned once, when the invite is created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

fn check_admin(identity: &Identity) -> Result<(), String> {
    (identity.user.role == "admin").then_some(()).ok_or_else(|| "Only admins can do this".to_string())
}

/// Create an invitation; returns it with its one-time token. Re-inviting an
/// email replaces its pending invitation.
pub async fn create_invite(identity: &Identity, email: &str, role: &str) -> Result<Invite, String> {
    check_admin(identity)?;
    let email = email.trim().to_lowercase();
    if !email.contains('@') || email.len() > 254 {
        return Err("Enter a valid email address".into());
    }
    let role = if role == "admin" { "admin" } else { "member" };
    let client = client().await?;
    let exists = client
        .query_opt("SELECT 1 FROM llmwiki_users WHERE email = $1", &[&email])
        .await
        .map_err(|e| db("invite", e))?;
    if exists.is_some() {
        return Err(format!("{email} already has an account"));
    }
    client
        .execute(
            "UPDATE llmwiki_invites SET revoked_at = now() WHERE org_id = $1 AND email = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
            &[&identity.org.id, &email],
        )
        .await
        .map_err(|e| db("invite", e))?;
    let token = format!("lwi_{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let row = client
        .query_one(
            &format!(
                "INSERT INTO llmwiki_invites (token_hash, org_id, email, role, invited_by, expires_at) \
                 VALUES ($1,$2,$3,$4,$5, now() + interval '{INVITE_DAYS} days') \
                 RETURNING to_char(created_at AT TIME ZONE 'UTC', {TS}), to_char(expires_at AT TIME ZONE 'UTC', {TS})"
            ),
            &[&hash_key(&token), &identity.org.id, &email, &role, &identity.user.id],
        )
        .await
        .map_err(|e| db("invite", e))?;
    log(&identity.org.id, None, Some(&identity.user.id), "invite.created", &email, json!({ "role": role })).await;
    Ok(Invite {
        email,
        role: role.into(),
        created_at: row.get(0),
        expires_at: row.get(1),
        invited_by: Some(identity.user.email.clone()),
        token: Some(token.clone()),
        id: Some(hash_key(&token)[..16].to_string()),
    })
}

pub async fn pending_invites(identity: &Identity) -> Result<Vec<Invite>, String> {
    check_admin(identity)?;
    let rows = client()
        .await?
        .query(
            &format!(
                "SELECT i.email, i.role, to_char(i.created_at AT TIME ZONE 'UTC', {TS}), to_char(i.expires_at AT TIME ZONE 'UTC', {TS}), \
                 u.email, left(i.token_hash, 16) FROM llmwiki_invites i LEFT JOIN llmwiki_users u ON u.id = i.invited_by \
                 WHERE i.org_id = $1 AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at > now() ORDER BY i.created_at DESC"
            ),
            &[&identity.org.id],
        )
        .await
        .map_err(|e| db("invites", e))?;
    Ok(rows
        .iter()
        .map(|r| Invite { email: r.get(0), role: r.get(1), created_at: r.get(2), expires_at: r.get(3), invited_by: r.get(4), token: None, id: r.get(5) })
        .collect())
}

/// Revoke by the short id shown in the pending list.
pub async fn revoke_invite(identity: &Identity, id: &str) -> Result<(), String> {
    check_admin(identity)?;
    let n = client()
        .await?
        .execute(
            "UPDATE llmwiki_invites SET revoked_at = now() WHERE org_id = $1 AND left(token_hash, 16) = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
            &[&identity.org.id, &id],
        )
        .await
        .map_err(|e| db("revoke invite", e))?;
    (n > 0).then_some(()).ok_or_else(|| "That invitation is not pending".into())
}

/// What an invite link is for (shown before the person signs up).
pub async fn invite_info(token: &str) -> Result<Option<Value>, String> {
    let row = client()
        .await?
        .query_opt(
            "SELECT i.email, i.role, o.name FROM llmwiki_invites i JOIN llmwiki_orgs o ON o.id = i.org_id \
             WHERE i.token_hash = $1 AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at > now()",
            &[&hash_key(token)],
        )
        .await
        .map_err(|e| db("invite lookup", e))?;
    Ok(row.map(|r| json!({ "email": r.get::<_, String>(0), "role": r.get::<_, String>(1), "orgName": r.get::<_, String>(2) })))
}

/// Accept an invitation: create the account with its personal workspace and
/// password. Returns the new user's id.
pub async fn accept_invite(token: &str, name: &str, password: &str, workspaces_root: &std::path::Path) -> Result<String, String> {
    super::auth::hash_password(password)?;
    let client = client().await?;
    // Claim the invite first so a link cannot be used twice.
    let row = client
        .query_opt(
            "UPDATE llmwiki_invites SET accepted_at = now() WHERE token_hash = $1 AND accepted_at IS NULL AND revoked_at IS NULL \
             AND expires_at > now() RETURNING org_id, email, role, invited_by",
            &[&hash_key(token)],
        )
        .await
        .map_err(|e| db("accept invite", e))?
        .ok_or("This invitation is no longer valid. Ask your admin for a new link.")?;
    let (org_id, email, role, invited_by): (String, String, String, Option<String>) = (row.get(0), row.get(1), row.get(2), row.get(3));
    let created = tenancy::create_user(&org_id, &email, name, &role, workspaces_root).await;
    let (user, _) = match created {
        Ok(user) => user,
        Err(e) => {
            let _ = client.execute("UPDATE llmwiki_invites SET accepted_at = NULL WHERE token_hash = $1", &[&hash_key(token)]).await;
            return Err(e);
        }
    };
    super::auth::set_password(&user.id, password).await?;
    log(&org_id, None, Some(&user.id), "invite.accepted", &email, json!({ "role": role, "invitedBy": invited_by })).await;
    if let Some(inviter) = &invited_by {
        let who = if name.trim().is_empty() { email.clone() } else { name.trim().to_string() };
        super::collab::notify(inviter, "joined", &format!("{who} joined"), &format!("{email} accepted your invitation."), None, None, Some(&user.id)).await;
    }
    Ok(user.id)
}

// ── People ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PersonRow {
    pub id: String,
    pub email: String,
    pub name: String,
    pub role: String,
    pub disabled: bool,
    pub created_at: String,
    pub last_seen_at: Option<String>,
    pub projects_owned: i64,
}

pub async fn people(identity: &Identity) -> Result<Vec<PersonRow>, String> {
    check_admin(identity)?;
    let rows = client()
        .await?
        .query(
            &format!(
                "SELECT u.id, u.email, u.name, u.role, u.disabled_at IS NOT NULL, to_char(u.created_at AT TIME ZONE 'UTC', {TS}), \
                 to_char(u.last_seen_at AT TIME ZONE 'UTC', {TS}), \
                 (SELECT count(*) FROM llmwiki_projects p WHERE p.owner_user_id = u.id AND p.archived_at IS NULL) \
                 FROM llmwiki_users u WHERE u.org_id = $1 ORDER BY u.disabled_at NULLS FIRST, u.name, u.email"
            ),
            &[&identity.org.id],
        )
        .await
        .map_err(|e| db("people", e))?;
    Ok(rows
        .iter()
        .map(|r| PersonRow {
            id: r.get(0),
            email: r.get(1),
            name: r.get(2),
            role: r.get(3),
            disabled: r.get(4),
            created_at: r.get(5),
            last_seen_at: r.get(6),
            projects_owned: r.get(7),
        })
        .collect())
}

async fn target_in_org(identity: &Identity, user_id: &str) -> Result<(String, String, bool), String> {
    let row = client()
        .await?
        .query_opt(
            "SELECT email, role, disabled_at IS NOT NULL FROM llmwiki_users WHERE id = $1 AND org_id = $2",
            &[&user_id, &identity.org.id],
        )
        .await
        .map_err(|e| db("person lookup", e))?
        .ok_or("No such person in your organization")?;
    Ok((row.get(0), row.get(1), row.get(2)))
}

async fn active_admins(org_id: &str) -> Result<i64, String> {
    Ok(client()
        .await?
        .query_one("SELECT count(*) FROM llmwiki_users WHERE org_id = $1 AND role = 'admin' AND disabled_at IS NULL", &[&org_id])
        .await
        .map_err(|e| db("admin count", e))?
        .get(0))
}

pub async fn set_role(identity: &Identity, user_id: &str, role: &str) -> Result<(), String> {
    check_admin(identity)?;
    let role = match role {
        "admin" | "member" => role,
        _ => return Err("role must be admin or member".into()),
    };
    let (email, current, _) = target_in_org(identity, user_id).await?;
    if current == "admin" && role == "member" && active_admins(&identity.org.id).await? <= 1 {
        return Err("The organization needs at least one admin".into());
    }
    client()
        .await?
        .execute("UPDATE llmwiki_users SET role = $2 WHERE id = $1", &[&user_id, &role])
        .await
        .map_err(|e| db("change role", e))?;
    log(&identity.org.id, None, Some(&identity.user.id), "person.role", &email, json!({ "from": current, "to": role })).await;
    Ok(())
}

/// Deactivate (signs them out everywhere and blocks sign-in and API keys) or
/// reactivate. Their projects and files stay.
pub async fn set_disabled(identity: &Identity, user_id: &str, disabled: bool) -> Result<(), String> {
    check_admin(identity)?;
    if user_id == identity.user.id {
        return Err("You cannot deactivate your own account".into());
    }
    let (email, role, _) = target_in_org(identity, user_id).await?;
    if disabled && role == "admin" && active_admins(&identity.org.id).await? <= 1 {
        return Err("The organization needs at least one admin".into());
    }
    let client = client().await?;
    client
        .execute(
            "UPDATE llmwiki_users SET disabled_at = CASE WHEN $2 THEN now() ELSE NULL END WHERE id = $1",
            &[&user_id, &disabled],
        )
        .await
        .map_err(|e| db("deactivate", e))?;
    if disabled {
        let _ = client.execute("DELETE FROM llmwiki_sessions WHERE user_id = $1", &[&user_id]).await;
    }
    let action = if disabled { "person.deactivated" } else { "person.reactivated" };
    log(&identity.org.id, None, Some(&identity.user.id), action, &email, json!({})).await;
    Ok(())
}

pub async fn reset_password(identity: &Identity, user_id: &str, password: &str) -> Result<(), String> {
    check_admin(identity)?;
    let (email, _, _) = target_in_org(identity, user_id).await?;
    super::auth::set_password(user_id, password).await?;
    log(&identity.org.id, None, Some(&identity.user.id), "person.password_reset", &email, json!({})).await;
    Ok(())
}

/// Record that a user was active (at most every few minutes).
pub async fn touch(user_id: &str) {
    if let Ok(client) = client().await {
        let _ = client
            .execute(
                "UPDATE llmwiki_users SET last_seen_at = now() WHERE id = $1 AND (last_seen_at IS NULL OR last_seen_at < now() - interval '5 minutes')",
                &[&user_id],
            )
            .await;
    }
}

// ── Usage ───────────────────────────────────────────────────────────────

pub async fn usage(identity: &Identity) -> Result<Value, String> {
    check_admin(identity)?;
    let client = client().await?;
    let one = |sql: &'static str| {
        let client = client.clone();
        let org = identity.org.id.clone();
        async move {
            client
                .query_one(sql, &[&org])
                .await
                .map(|r| r.get::<_, i64>(0))
                .unwrap_or(0)
        }
    };
    let people = one("SELECT count(*) FROM llmwiki_users WHERE org_id = $1 AND disabled_at IS NULL").await;
    let active_30 = one("SELECT count(*) FROM llmwiki_users WHERE org_id = $1 AND last_seen_at > now() - interval '30 days'").await;
    let projects = one("SELECT count(*) FROM llmwiki_projects WHERE org_id = $1 AND archived_at IS NULL").await;
    let imports = one(
        "SELECT count(*) FROM llmwiki_ingest_jobs j JOIN llmwiki_users u ON u.id = j.user_id \
         WHERE u.org_id = $1 AND j.status = 'done' AND j.finished_at > now() - interval '30 days'",
    )
    .await;
    let failed = one(
        "SELECT count(*) FROM llmwiki_ingest_jobs j JOIN llmwiki_users u ON u.id = j.user_id \
         WHERE u.org_id = $1 AND j.status = 'failed' AND j.finished_at > now() - interval '30 days'",
    )
    .await;
    let pending = invites_pending_count(&client, &identity.org.id).await;
    Ok(json!({
        "people": people,
        "activeLast30Days": active_30,
        "projects": projects,
        "importsLast30Days": imports,
        "failedImportsLast30Days": failed,
        "pendingInvites": pending,
    }))
}

async fn invites_pending_count(client: &tokio_postgres::Client, org_id: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM llmwiki_invites WHERE org_id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()",
            &[&org_id],
        )
        .await
        .map(|r| r.get(0))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn invites_people_and_audit() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join(format!("llm-wiki-admin-{}", uuid::Uuid::new_v4()));
        let s = uuid::Uuid::new_v4().simple().to_string();
        let org = tenancy::create_org("Acme").await.unwrap();
        let (admin_user, _) = tenancy::create_user(&org.id, &format!("boss-{s}@x.com"), "Boss", "admin", &root).await.unwrap();
        let admin = tenancy::identity_for_user(&admin_user.id).await.unwrap().unwrap();
        client().await.unwrap();

        let invite = create_invite(&admin, &format!("New-{s}@X.com"), "member").await.unwrap();
        let token = invite.token.clone().unwrap();
        assert_eq!(pending_invites(&admin).await.unwrap().len(), 1);
        assert_eq!(invite_info(&token).await.unwrap().unwrap()["orgName"], "Acme");
        assert!(accept_invite(&token, "New", "short", &root).await.is_err(), "password rules apply");
        let new_id = accept_invite(&token, "New Person", "a long enough password", &root).await.unwrap();
        assert!(accept_invite(&token, "Again", "a long enough password", &root).await.is_err(), "links work once");
        assert!(invite_info(&token).await.unwrap().is_none());
        assert!(super::super::auth::login(&format!("new-{s}@x.com"), "a long enough password").await.unwrap().is_some());

        let member = tenancy::identity_for_user(&new_id).await.unwrap().unwrap();
        assert!(people(&member).await.is_err(), "members cannot manage people");
        assert!(create_invite(&member, "x@y.com", "member").await.is_err());
        assert_eq!(people(&admin).await.unwrap().len(), 2);

        assert!(set_role(&admin, &admin_user.id, "member").await.is_err(), "keeps one admin");
        assert!(set_disabled(&admin, &admin_user.id, true).await.is_err(), "cannot deactivate yourself");
        set_disabled(&admin, &new_id, true).await.unwrap();
        assert!(super::super::auth::login(&format!("new-{s}@x.com"), "a long enough password").await.unwrap().is_none(), "deactivated cannot sign in");
        set_disabled(&admin, &new_id, false).await.unwrap();
        reset_password(&admin, &new_id, "another long password").await.unwrap();
        assert!(super::super::auth::login(&format!("new-{s}@x.com"), "another long password").await.unwrap().is_some());

        let audit = org_audit(&org.id, 50, None).await.unwrap();
        let actions: Vec<&str> = audit.iter().map(|a| a.action.as_str()).collect();
        for expected in ["invite.created", "invite.accepted", "person.deactivated", "person.reactivated", "person.password_reset"] {
            assert!(actions.contains(&expected), "{expected} in {actions:?}");
        }
        assert_eq!(usage(&admin).await.unwrap()["people"], 2);

        for user in [&new_id, &admin_user.id] {
            tenancy::delete_user(user).await.unwrap();
        }
        let c = client().await.unwrap();
        c.execute("DELETE FROM llmwiki_activity WHERE org_id = $1", &[&org.id]).await.unwrap();
        c.execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org.id]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }
}
