//! Server-side wiki building: ingest jobs in Postgres. The server is the only
//! writer; browsers enqueue and watch, and `ingest-worker` processes (Node,
//! running the app's own `autoIngest`) claim jobs and act as the user who
//! queued them. See plans/multi-user-collaboration.md (phase 2).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands::tenancy;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_ingest_jobs (
    id              text        PRIMARY KEY,
    project_id      text        NOT NULL,
    project_path    text        NOT NULL,
    user_id         text        NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE,
    source_path     text        NOT NULL,
    folder_context  text        NOT NULL DEFAULT '',
    status          text        NOT NULL DEFAULT 'pending',
    error           text,
    retry_count     integer     NOT NULL DEFAULT 0,
    position        bigserial,
    added_at        bigint      NOT NULL,
    started_at      timestamptz,
    finished_at     timestamptz,
    heartbeat_at    timestamptz,
    worker_id       text,
    cancel_requested boolean    NOT NULL DEFAULT false,
    written_files   jsonb       NOT NULL DEFAULT '[]'::jsonb
);
CREATE UNIQUE INDEX IF NOT EXISTS llmwiki_ingest_jobs_one_pending
    ON llmwiki_ingest_jobs (project_path, source_path) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS llmwiki_ingest_jobs_queue ON llmwiki_ingest_jobs (status, position);
CREATE INDEX IF NOT EXISTS llmwiki_ingest_jobs_project ON llmwiki_ingest_jobs (project_path, status);
CREATE TABLE IF NOT EXISTS llmwiki_ingest_state (
    project_path text PRIMARY KEY,
    paused       boolean NOT NULL DEFAULT false
);
-- ingest: build wiki pages from the source; delete: remove what was built
-- from a source that is gone (wiki pages, passages, graph facts).
ALTER TABLE llmwiki_ingest_jobs ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'ingest';
ALTER TABLE llmwiki_ingest_jobs ADD COLUMN IF NOT EXISTS progress integer NOT NULL DEFAULT 0;
"#;

/// A job whose worker stopped sending heartbeats goes back to the queue.
const STALE_AFTER: &str = "5 minutes";

async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = tenancy::schema_ready().await?;
    crate::commands::source_index::ensure_once(&client, "jobs", SCHEMA_SQL).await.map_err(|e| format!("jobs schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

/// The browser's `IngestTask` shape.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub project_id: String,
    pub source_path: String,
    pub folder_context: String,
    pub status: String,
    pub added_at: i64,
    pub error: Option<String>,
    pub retry_count: i32,
    pub queued_by: String,
    pub progress: i32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub pending: i64,
    pub processing: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub completed: i64,
    pub total: i64,
    pub paused: bool,
    pub user_paused: bool,
    pub blocked_on_llm_config: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Claimed {
    pub id: String,
    pub project_id: String,
    pub project_path: String,
    pub user_id: String,
    pub source_path: String,
    pub folder_context: String,
    /// `ingest` or `delete`.
    pub kind: String,
}

pub async fn list(project_path: &str) -> Result<(Vec<Task>, Summary), String> {
    let client = client().await?;
    let rows = client
        .query(
            "SELECT j.id, j.project_id, j.source_path, j.folder_context, j.status, j.added_at, j.error, j.retry_count, \
             COALESCE(u.name, u.email, ''), CASE WHEN j.status = 'pending' THEN 0 ELSE j.progress END \
             FROM llmwiki_ingest_jobs j LEFT JOIN llmwiki_users u ON u.id = j.user_id \
             WHERE j.project_path = $1 AND j.status <> 'done' ORDER BY j.position",
            &[&project_path],
        )
        .await
        .map_err(|e| db("job list", e))?;
    let tasks: Vec<Task> = rows
        .iter()
        .map(|r| Task {
            id: r.get(0),
            project_id: r.get(1),
            source_path: r.get(2),
            folder_context: r.get(3),
            status: r.get(4),
            added_at: r.get(5),
            error: r.get(6),
            retry_count: r.get(7),
            queued_by: r.get(8),
            progress: r.get(9),
        })
        .collect();
    let completed: i64 = client
        .query_one(
            "SELECT count(*) FROM llmwiki_ingest_jobs WHERE project_path = $1 AND status = 'done' AND finished_at > now() - interval '1 hour'",
            &[&project_path],
        )
        .await
        .map_err(|e| db("job summary", e))?
        .get(0);
    let paused: bool = client
        .query_opt("SELECT paused FROM llmwiki_ingest_state WHERE project_path = $1", &[&project_path])
        .await
        .map_err(|e| db("job summary", e))?
        .map(|r| r.get(0))
        .unwrap_or(false);
    let count = |s: &str| tasks.iter().filter(|t| t.status == s).count() as i64;
    let summary = Summary {
        pending: count("pending"),
        processing: count("processing"),
        failed: count("failed"),
        cancelled: count("cancelled"),
        completed,
        total: tasks.len() as i64 + completed,
        paused,
        user_paused: paused,
        blocked_on_llm_config: false,
    };
    Ok((tasks, summary))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewFile {
    pub source_path: String,
    #[serde(default)]
    pub folder_context: String,
}

/// Queue files; a source already waiting keeps its place.
pub async fn enqueue(user_id: &str, project_id: &str, project_path: &str, files: &[NewFile]) -> Result<Vec<String>, String> {
    enqueue_kind(user_id, project_id, project_path, files, "ingest").await
}

/// Queue files for `kind` (`ingest` or `delete`). A source already waiting
/// keeps its place and takes the latest intent: a delete queued after an
/// ingest that has not started replaces it, and the other way round.
pub async fn enqueue_kind(user_id: &str, project_id: &str, project_path: &str, files: &[NewFile], kind: &str) -> Result<Vec<String>, String> {
    let kind = if kind == "delete" { "delete" } else { "ingest" };
    let client = client().await?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut ids = Vec::new();
    for file in files {
        let source = file.source_path.trim();
        if source.is_empty() || source.split('/').any(|p| p == "..") {
            return Err(format!("Invalid source path: {source}"));
        }
        let id = format!("job_{}", uuid::Uuid::new_v4().simple());
        let row = client
            .query_one(
                "INSERT INTO llmwiki_ingest_jobs (id, project_id, project_path, user_id, source_path, folder_context, added_at, kind) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8) \
                 ON CONFLICT (project_path, source_path) WHERE status = 'pending' \
                 DO UPDATE SET folder_context = EXCLUDED.folder_context, kind = EXCLUDED.kind \
                 RETURNING id",
                &[&id, &project_id, &project_path, &user_id, &source, &file.folder_context, &now, &kind],
            )
            .await
            .map_err(|e| db("enqueue", e))?;
        ids.push(row.get(0));
    }
    Ok(ids)
}

/// Queue actions from the browser, all limited to one project.
pub async fn act(project_path: &str, action: &str, ids: &[String], sources: &[String], direction: Option<&str>) -> Result<Value, String> {
    let client = client().await?;
    let n = match action {
        "cancel" => {
            let a = client
                .execute(
                    "UPDATE llmwiki_ingest_jobs SET status = 'cancelled', finished_at = now() WHERE project_path = $1 AND id = ANY($2) AND status = 'pending'",
                    &[&project_path, &ids],
                )
                .await
                .map_err(|e| db("cancel", e))?;
            let b = client
                .execute(
                    "UPDATE llmwiki_ingest_jobs SET cancel_requested = true WHERE project_path = $1 AND id = ANY($2) AND status = 'processing'",
                    &[&project_path, &ids],
                )
                .await
                .map_err(|e| db("cancel", e))?;
            a + b
        }
        "cancelAll" => {
            let a = client
                .execute("UPDATE llmwiki_ingest_jobs SET status = 'cancelled', finished_at = now() WHERE project_path = $1 AND status = 'pending'", &[&project_path])
                .await
                .map_err(|e| db("cancel all", e))?;
            let b = client
                .execute("UPDATE llmwiki_ingest_jobs SET cancel_requested = true WHERE project_path = $1 AND status = 'processing'", &[&project_path])
                .await
                .map_err(|e| db("cancel all", e))?;
            a + b
        }
        "retry" | "retryStopped" => {
            // A source that is already waiting again is not duplicated.
            let filter = if action == "retry" { "AND id = ANY($2)" } else { "AND $2::text[] IS NOT NULL" };
            client
                .execute(
                    &format!(
                        "UPDATE llmwiki_ingest_jobs j SET status = 'pending', error = NULL, retry_count = retry_count + 1, \
                         cancel_requested = false, worker_id = NULL, position = nextval(pg_get_serial_sequence('llmwiki_ingest_jobs', 'position')) \
                         WHERE project_path = $1 AND status IN ('failed', 'cancelled') {filter} \
                         AND NOT EXISTS (SELECT 1 FROM llmwiki_ingest_jobs p WHERE p.project_path = j.project_path AND p.source_path = j.source_path AND p.status = 'pending')"
                    ),
                    &[&project_path, &ids],
                )
                .await
                .map_err(|e| db("retry", e))?
        }
        "remove" => client
            .execute("DELETE FROM llmwiki_ingest_jobs WHERE project_path = $1 AND id = ANY($2) AND status <> 'processing'", &[&project_path, &ids])
            .await
            .map_err(|e| db("remove", e))?,
        "clearCompleted" => client
            .execute("DELETE FROM llmwiki_ingest_jobs WHERE project_path = $1 AND status = 'done'", &[&project_path])
            .await
            .map_err(|e| db("clear", e))?,
        "discardSources" => client
            .execute(
                "DELETE FROM llmwiki_ingest_jobs WHERE project_path = $1 AND source_path = ANY($2) AND status IN ('pending', 'failed', 'cancelled')",
                &[&project_path, &sources],
            )
            .await
            .map_err(|e| db("discard", e))?,
        "move" => {
            let Some(id) = ids.first() else { return Err("move needs one task id".into()) };
            let up = direction == Some("up");
            let neighbour = client
                .query_opt(
                    &format!(
                        "SELECT n.id, n.position, j.position FROM llmwiki_ingest_jobs j JOIN llmwiki_ingest_jobs n ON n.project_path = j.project_path \
                         AND n.status = 'pending' AND n.position {} j.position WHERE j.id = $1 AND j.project_path = $2 AND j.status = 'pending' \
                         ORDER BY n.position {} LIMIT 1",
                        if up { "<" } else { ">" },
                        if up { "DESC" } else { "ASC" }
                    ),
                    &[&id, &project_path],
                )
                .await
                .map_err(|e| db("move", e))?;
            match neighbour {
                Some(row) => {
                    let (other, other_pos, own_pos): (String, i64, i64) = (row.get(0), row.get(1), row.get(2));
                    client
                        .execute(
                            "UPDATE llmwiki_ingest_jobs SET position = CASE id WHEN $1 THEN $3::bigint ELSE $4::bigint END WHERE id IN ($1, $2)",
                            &[&id, &other, &other_pos, &own_pos],
                        )
                        .await
                        .map_err(|e| db("move", e))?
                }
                None => 0,
            }
        }
        "pause" | "resume" => {
            let paused = action == "pause";
            client
                .execute(
                    "INSERT INTO llmwiki_ingest_state (project_path, paused) VALUES ($1, $2) ON CONFLICT (project_path) DO UPDATE SET paused = EXCLUDED.paused",
                    &[&project_path, &paused],
                )
                .await
                .map_err(|e| db("pause", e))?
        }
        other => return Err(format!("Unknown queue action: {other}")),
    };
    Ok(json!({ "changed": n }))
}

/// Next job for a worker: oldest pending job in an unpaused project with no
/// job already running (one at a time per project, like the desktop app).
pub async fn claim(worker_id: &str) -> Result<Option<Claimed>, String> {
    let client = client().await?;
    // A stalled job goes back to the queue, unless the same file was queued
    // again meanwhile: then the newer job does the work, and the stalled one
    // is closed (one pending job per file).
    client
        .execute(
            &format!(
                "UPDATE llmwiki_ingest_jobs j SET status = 'cancelled', worker_id = NULL, finished_at = now(), \
                   error = 'Replaced by a newer import of the same file' \
                 WHERE j.status = 'processing' AND j.heartbeat_at < now() - interval '{STALE_AFTER}' \
                   AND EXISTS (SELECT 1 FROM llmwiki_ingest_jobs p WHERE p.status = 'pending' \
                     AND p.project_path = j.project_path AND p.source_path = j.source_path)"
            ),
            &[],
        )
        .await
        .map_err(|e| db("close replaced stale jobs", e))?;
    client
        .execute(
            &format!(
                "UPDATE llmwiki_ingest_jobs SET status = 'pending', worker_id = NULL \
                 WHERE status = 'processing' AND heartbeat_at < now() - interval '{STALE_AFTER}'"
            ),
            &[],
        )
        .await
        .map_err(|e| db("requeue stale jobs", e))?;
    let row = client
        .query_opt(
            "UPDATE llmwiki_ingest_jobs SET status = 'processing', worker_id = $1, started_at = now(), heartbeat_at = now(), \
             error = NULL, cancel_requested = false, progress = 0 \
             WHERE id = (SELECT j.id FROM llmwiki_ingest_jobs j \
               WHERE j.status = 'pending' \
               AND NOT EXISTS (SELECT 1 FROM llmwiki_ingest_state s WHERE s.project_path = j.project_path AND s.paused) \
               AND NOT EXISTS (SELECT 1 FROM llmwiki_ingest_jobs r WHERE r.project_path = j.project_path AND r.status = 'processing') \
               ORDER BY j.position FOR UPDATE SKIP LOCKED LIMIT 1) \
             RETURNING id, project_id, project_path, user_id, source_path, folder_context, kind",
            &[&worker_id],
        )
        .await
        .map_err(|e| db("claim", e))?;
    Ok(row.map(|r| Claimed {
        id: r.get(0),
        project_id: r.get(1),
        project_path: r.get(2),
        user_id: r.get(3),
        source_path: r.get(4),
        folder_context: r.get(5),
        kind: r.get(6),
    }))
}

/// Keep a job alive; returns whether someone asked to cancel it.
pub async fn heartbeat(id: &str, worker_id: Option<&str>, progress: Option<i32>) -> Result<bool, String> {
    let progress = progress.map(|percent| percent.clamp(0, 99));
    let row = client()
        .await?
        .query_opt(
            "UPDATE llmwiki_ingest_jobs SET heartbeat_at = now(), progress = GREATEST(progress, $3::integer) \
             WHERE id = $1 AND status = 'processing' AND ($2::text IS NULL OR worker_id = $2) RETURNING cancel_requested",
            &[&id, &worker_id, &progress],
        )
        .await
        .map_err(|e| db("heartbeat", e))?;
    Ok(row.map(|r| r.get(0)).unwrap_or(true))
}

pub async fn finish(id: &str, status: &str, error: Option<&str>, written: &Value) -> Result<(), String> {
    let status = match status {
        "done" | "failed" | "cancelled" => status,
        _ => "failed",
    };
    client()
        .await?
        .execute(
            "UPDATE llmwiki_ingest_jobs SET status = $2, error = $3, written_files = $4::text::jsonb, \
             finished_at = now(), worker_id = NULL, progress = CASE WHEN $2 = 'done' THEN 100 ELSE progress END \
             WHERE id = $1 AND status = 'processing'",
            &[&id, &status, &error, &written.to_string()],
        )
        .await
        .map_err(|e| db("finish", e))?;
    Ok(())
}

/// Project and the users to notify about a job (everyone in the org of the
/// user who queued it; the event carries only the opaque project id).
pub async fn job_audience(id: &str) -> Result<Option<(String, String, Vec<String>)>, String> {
    let client = client().await?;
    let Some(row) = client
        .query_opt(
            "SELECT j.project_id, j.project_path, u.org_id FROM llmwiki_ingest_jobs j JOIN llmwiki_users u ON u.id = j.user_id WHERE j.id = $1",
            &[&id],
        )
        .await
        .map_err(|e| db("job lookup", e))?
    else {
        return Ok(None);
    };
    let org: String = row.get(2);
    let users = org_users(&client, &org).await?;
    Ok(Some((row.get(0), row.get(1), users)))
}

/// (user id, project path, source path) of a job.
pub async fn job_owner(id: &str) -> Result<Option<(String, String, String)>, String> {
    let row = client()
        .await?
        .query_opt("SELECT user_id, project_path, source_path FROM llmwiki_ingest_jobs WHERE id = $1", &[&id])
        .await
        .map_err(|e| db("job lookup", e))?;
    Ok(row.map(|r| (r.get(0), r.get(1), r.get(2))))
}

pub async fn org_user_ids(org_id: &str) -> Result<Vec<String>, String> {
    let client = client().await?;
    org_users(&client, org_id).await
}

async fn org_users(client: &tokio_postgres::Client, org_id: &str) -> Result<Vec<String>, String> {
    Ok(client
        .query("SELECT id FROM llmwiki_users WHERE org_id = $1", &[&org_id])
        .await
        .map_err(|e| db("org users", e))?
        .iter()
        .map(|r| r.get(0))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn queue_claim_cancel_and_retry() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join(format!("llm-wiki-jobs-{}", uuid::Uuid::new_v4()));
        let org = tenancy::create_org("Jobs").await.unwrap();
        let (user, home) = tenancy::create_user(&org.id, &format!("j-{}@x.com", uuid::Uuid::new_v4().simple()), "J", "member", &root).await.unwrap();
        let p = home.project_path.clone();
        let file = |s: &str| NewFile { source_path: s.into(), folder_context: String::new() };

        let ids = enqueue(&user.id, "pid", &p, &[file("raw/sources/a.pdf"), file("raw/sources/b.pdf")]).await.unwrap();
        let again = enqueue(&user.id, "pid", &p, &[file("raw/sources/a.pdf")]).await.unwrap();
        assert_eq!(again[0], ids[0], "a waiting source keeps its place");
        assert!(enqueue(&user.id, "pid", &p, &[file("../etc/passwd")]).await.is_err());

        act(&p, "move", &[ids[1].clone()], &[], Some("up")).await.unwrap();
        let (tasks, summary) = list(&p).await.unwrap();
        assert_eq!(tasks[0].source_path, "raw/sources/b.pdf", "moved up");
        assert_eq!(summary.pending, 2);

        act(&p, "pause", &[], &[], None).await.unwrap();
        assert!(claim("w").await.unwrap().map(|c| c.project_path != p).unwrap_or(true), "paused projects are skipped");
        act(&p, "resume", &[], &[], None).await.unwrap();

        // Drain other projects' leftovers from earlier runs is not needed: claim
        // until we get ours.
        let mut mine = None;
        for _ in 0..50 {
            match claim("w").await.unwrap() {
                Some(c) if c.project_path == p => {
                    mine = Some(c);
                    break;
                }
                Some(other) => finish(&other.id, "failed", Some("test cleanup"), &json!([])).await.unwrap(),
                None => break,
            }
        }
        let first = mine.expect("claimed");
        assert_eq!(first.source_path, "raw/sources/b.pdf");
        assert!(claim("w").await.unwrap().map(|c| c.project_path != p).unwrap_or(true), "one job at a time per project");

        assert!(!heartbeat(&first.id, Some("w"), Some(40)).await.unwrap());
        assert!(!heartbeat(&first.id, Some("w"), Some(10)).await.unwrap());
        assert!(heartbeat(&first.id, Some("other"), Some(90)).await.unwrap());
        assert_eq!(list(&p).await.unwrap().0[0].progress, 40);
        act(&p, "cancel", &[first.id.clone()], &[], None).await.unwrap();
        assert!(heartbeat(&first.id, None, None).await.unwrap(), "running job sees the cancel request");
        finish(&first.id, "cancelled", Some("Ingest cancelled"), &json!([])).await.unwrap();

        let second = claim("w").await.unwrap().expect("next job");
        assert_eq!(second.source_path, "raw/sources/a.pdf");
        finish(&second.id, "done", None, &json!(["wiki/sources/a.md"])).await.unwrap();

        act(&p, "retryStopped", &[], &[], None).await.unwrap();
        let (tasks, summary) = list(&p).await.unwrap();
        assert_eq!((tasks.len(), summary.completed, summary.pending), (1, 1, 1), "{tasks:?}");
        assert_eq!(tasks[0].retry_count, 1);
        assert_eq!(tasks[0].progress, 0, "retry starts at zero");
        act(&p, "remove", &[tasks[0].id.clone()], &[], None).await.unwrap();
        assert!(list(&p).await.unwrap().0.is_empty());

        tenancy::delete_user(&user.id).await.unwrap();
        tenancy::schema_ready().await.unwrap().execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org.id]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }
}
