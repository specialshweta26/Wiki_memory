//! Collaboration for the hosted app (phase 4): comments on wiki pages and
//! in-app notifications. Comments are open to everyone who can read the
//! project (viewers included); notifications go to the people concerned and
//! arrive live through the `notification` event.

use serde::Serialize;
use serde_json::{json, Value};

use crate::commands::tenancy;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_comments (
    id          bigserial   PRIMARY KEY,
    project_id  text        NOT NULL,
    page        text        NOT NULL,
    user_id     text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    body        text        NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    resolved_at timestamptz,
    resolved_by text
);
CREATE INDEX IF NOT EXISTS llmwiki_comments_page ON llmwiki_comments (project_id, page, id);
CREATE TABLE IF NOT EXISTS llmwiki_notifications (
    id         bigserial   PRIMARY KEY,
    user_id    text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    kind       text        NOT NULL,
    title      text        NOT NULL,
    body       text        NOT NULL DEFAULT '',
    project_id text,
    page       text,
    actor_id   text,
    created_at timestamptz NOT NULL DEFAULT now(),
    read_at    timestamptz
);
CREATE INDEX IF NOT EXISTS llmwiki_notifications_user ON llmwiki_notifications (user_id, id DESC);
"#;

const MAX_COMMENT_CHARS: usize = 4_000;
const TS: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = tenancy::schema_ready().await?;
    crate::commands::source_index::ensure_once(&client, "collab", SCHEMA_SQL).await.map_err(|e| format!("collaboration schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

// ── Notifications ───────────────────────────────────────────────────────

/// Notify one person (never the actor themselves) and push it live.
pub async fn notify(user_id: &str, kind: &str, title: &str, body: &str, project_id: Option<&str>, page: Option<&str>, actor_id: Option<&str>) {
    if actor_id == Some(user_id) {
        return;
    }
    let result = async {
        let row = client()
            .await?
            .query_one(
                "INSERT INTO llmwiki_notifications (user_id, kind, title, body, project_id, page, actor_id) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING id",
                &[&user_id, &kind, &title, &body, &project_id, &page, &actor_id],
            )
            .await
            .map_err(|e| db("notify", e))?;
        Ok::<i64, String>(row.get(0))
    }
    .await;
    match result {
        Ok(id) => super::events::emit(user_id, "notification", json!({ "id": id, "kind": kind, "title": title })),
        Err(e) => eprintln!("[notify] {kind} for {user_id} not saved: {e}"),
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub project_id: Option<String>,
    pub page: Option<String>,
    pub created_at: String,
    pub read: bool,
}

pub async fn list_notifications(user_id: &str, limit: i64) -> Result<(Vec<Notification>, i64), String> {
    let client = client().await?;
    let rows = client
        .query(
            &format!(
                "SELECT id, kind, title, body, project_id, page, to_char(created_at AT TIME ZONE 'UTC', {TS}), read_at IS NOT NULL \
                 FROM llmwiki_notifications WHERE user_id = $1 ORDER BY id DESC LIMIT $2"
            ),
            &[&user_id, &limit.clamp(1, 100)],
        )
        .await
        .map_err(|e| db("notifications", e))?;
    let unread: i64 = client
        .query_one("SELECT count(*) FROM llmwiki_notifications WHERE user_id = $1 AND read_at IS NULL", &[&user_id])
        .await
        .map_err(|e| db("notifications", e))?
        .get(0);
    Ok((
        rows.iter()
            .map(|r| Notification {
                id: r.get(0),
                kind: r.get(1),
                title: r.get(2),
                body: r.get(3),
                project_id: r.get(4),
                page: r.get(5),
                created_at: r.get(6),
                read: r.get(7),
            })
            .collect(),
        unread,
    ))
}

/// Mark some (or, with an empty list, all) of a user's notifications read.
pub async fn mark_read(user_id: &str, ids: &[i64]) -> Result<u64, String> {
    let client = client().await?;
    let n = if ids.is_empty() {
        client
            .execute("UPDATE llmwiki_notifications SET read_at = now() WHERE user_id = $1 AND read_at IS NULL", &[&user_id])
            .await
    } else {
        client
            .execute(
                "UPDATE llmwiki_notifications SET read_at = now() WHERE user_id = $1 AND id = ANY($2) AND read_at IS NULL",
                &[&user_id, &ids],
            )
            .await
    }
    .map_err(|e| db("mark read", e))?;
    Ok(n)
}

// ── Comments ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: i64,
    pub page: String,
    pub body: String,
    pub created_at: String,
    pub resolved: bool,
    pub author: Value,
}

pub async fn list_comments(project_id: &str, page: &str) -> Result<Vec<Comment>, String> {
    let rows = client()
        .await?
        .query(
            &format!(
                "SELECT c.id, c.page, c.body, to_char(c.created_at AT TIME ZONE 'UTC', {TS}), c.resolved_at IS NOT NULL, \
                 u.id, u.email, u.name FROM llmwiki_comments c JOIN llmwiki_users u ON u.id = c.user_id \
                 WHERE c.project_id = $1 AND c.page = $2 ORDER BY c.id"
            ),
            &[&project_id, &page],
        )
        .await
        .map_err(|e| db("comments", e))?;
    Ok(rows
        .iter()
        .map(|r| Comment {
            id: r.get(0),
            page: r.get(1),
            body: r.get(2),
            created_at: r.get(3),
            resolved: r.get(4),
            author: json!({ "id": r.get::<_, String>(5), "email": r.get::<_, String>(6), "name": r.get::<_, String>(7) }),
        })
        .collect())
}

/// Add a comment. Returns it plus the people to notify: everyone else who
/// commented on the page, and the project owner.
pub async fn add_comment(project_id: &str, page: &str, user_id: &str, body: &str, owner_id: Option<&str>) -> Result<(Comment, Vec<String>), String> {
    let body = body.trim();
    if body.is_empty() {
        return Err("A comment cannot be empty".into());
    }
    if body.chars().count() > MAX_COMMENT_CHARS {
        return Err(format!("Comments are limited to {MAX_COMMENT_CHARS} characters"));
    }
    if page.is_empty() || page.split('/').any(|p| p == "..") || page.starts_with('/') {
        return Err("Invalid page".into());
    }
    let client = client().await?;
    let id: i64 = client
        .query_one(
            "INSERT INTO llmwiki_comments (project_id, page, user_id, body) VALUES ($1,$2,$3,$4) RETURNING id",
            &[&project_id, &page, &user_id, &body],
        )
        .await
        .map_err(|e| db("add comment", e))?
        .get(0);
    let mut audience: Vec<String> = client
        .query(
            "SELECT DISTINCT user_id FROM llmwiki_comments WHERE project_id = $1 AND page = $2 AND user_id <> $3",
            &[&project_id, &page, &user_id],
        )
        .await
        .map_err(|e| db("comment audience", e))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    if let Some(owner) = owner_id.filter(|o| *o != user_id) {
        if !audience.iter().any(|a| a == owner) {
            audience.push(owner.to_string());
        }
    }
    let comment = list_comments(project_id, page)
        .await?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or("comment vanished")?;
    Ok((comment, audience))
}

/// Delete (author, or project owner) or resolve/reopen (any editor) a
/// comment. Returns the page it was on.
pub async fn change_comment(id: i64, project_id: &str, user_id: &str, can_moderate: bool, action: &str) -> Result<String, String> {
    let client = client().await?;
    let row = client
        .query_opt("SELECT user_id, page FROM llmwiki_comments WHERE id = $1 AND project_id = $2", &[&id, &project_id])
        .await
        .map_err(|e| db("comment lookup", e))?
        .ok_or("No such comment")?;
    let (author, page): (String, String) = (row.get(0), row.get(1));
    match action {
        "delete" => {
            if author != user_id && !can_moderate {
                return Err("Only the author or the project owner can delete a comment".into());
            }
            client.execute("DELETE FROM llmwiki_comments WHERE id = $1", &[&id]).await.map_err(|e| db("delete comment", e))?;
        }
        "resolve" | "reopen" => {
            if author != user_id && !can_moderate {
                return Err("Only the author or an editor can resolve a comment".into());
            }
            let resolved = action == "resolve";
            client
                .execute(
                    "UPDATE llmwiki_comments SET resolved_at = CASE WHEN $2 THEN now() ELSE NULL END, resolved_by = CASE WHEN $2 THEN $3 ELSE NULL END WHERE id = $1",
                    &[&id, &resolved, &user_id],
                )
                .await
                .map_err(|e| db("resolve comment", e))?;
        }
        _ => return Err(format!("Unknown comment action: {action}")),
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn comments_and_notifications() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join(format!("llm-wiki-collab-{}", uuid::Uuid::new_v4()));
        let s = uuid::Uuid::new_v4().simple().to_string();
        let org = tenancy::create_org("Acme").await.unwrap();
        let (owner, _) = tenancy::create_user(&org.id, &format!("o-{s}@x.com"), "Owner", "member", &root).await.unwrap();
        let (ravi, _) = tenancy::create_user(&org.id, &format!("r-{s}@x.com"), "Ravi", "member", &root).await.unwrap();
        let project = format!("prj_test_{s}");

        let (_, audience) = add_comment(&project, "wiki/pricing.md", &ravi.id, "Is the Q1 price final?", Some(&owner.id)).await.unwrap();
        assert_eq!(audience, vec![owner.id.clone()], "the owner hears about a new thread");
        for id in &audience {
            notify(id, "comment", "Ravi commented on pricing", "Is the Q1 price final?", Some(&project), Some("wiki/pricing.md"), Some(&ravi.id)).await;
        }
        let (_, audience) = add_comment(&project, "wiki/pricing.md", &owner.id, "Yes, approved.", Some(&owner.id)).await.unwrap();
        assert_eq!(audience, vec![ravi.id.clone()], "earlier commenters hear replies; the actor does not");
        notify(&owner.id, "comment", "self", "", None, None, Some(&owner.id)).await;

        let (list, unread) = list_notifications(&owner.id, 20).await.unwrap();
        assert_eq!((list.len(), unread), (1, 1), "no notification for your own action");
        mark_read(&owner.id, &[]).await.unwrap();
        assert_eq!(list_notifications(&owner.id, 20).await.unwrap().1, 0);

        let comments = list_comments(&project, "wiki/pricing.md").await.unwrap();
        assert_eq!(comments.len(), 2);
        assert!(add_comment(&project, "../etc/passwd", &ravi.id, "x", None).await.is_err());
        assert!(add_comment(&project, "wiki/pricing.md", &ravi.id, "   ", None).await.is_err());
        assert!(change_comment(comments[1].id, &project, &ravi.id, false, "delete").await.is_err(), "not your comment");
        change_comment(comments[0].id, &project, &ravi.id, false, "resolve").await.unwrap();
        assert!(list_comments(&project, "wiki/pricing.md").await.unwrap()[0].resolved);
        change_comment(comments[1].id, &project, &ravi.id, true, "delete").await.unwrap();
        assert_eq!(list_comments(&project, "wiki/pricing.md").await.unwrap().len(), 1);

        for user in [&owner.id, &ravi.id] {
            tenancy::delete_user(user).await.unwrap();
        }
        tenancy::schema_ready().await.unwrap().execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org.id]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }
}
