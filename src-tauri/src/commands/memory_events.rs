//! Asynchronous memory writes: `POST …/memories` with `async: true` returns
//! an event id at once and extracts in the background; `GET
//! …/memories/events/{id}` reports PENDING, SUCCEEDED (with the same results a
//! synchronous add returns) or FAILED (with the error). Events are kept per
//! project and owner, so a caller only sees their own.

use serde::Serialize;
use serde_json::Value;
use tokio_postgres::Client;

use crate::commands::memory::MemoryEvent;
use crate::commands::source_index::{active_client, project_key};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_memory_events (
    id          text        PRIMARY KEY,
    project_key text        NOT NULL,
    user_id     text        NOT NULL DEFAULT '',
    status      text        NOT NULL DEFAULT 'PENDING',
    results     jsonb       NOT NULL DEFAULT '[]'::jsonb,
    error       text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);
CREATE INDEX IF NOT EXISTS llmwiki_memory_events_created ON llmwiki_memory_events (created_at);
"#;

/// Finished events older than this are removed when new ones are created.
const KEEP_DAYS: i32 = 7;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEventStatus {
    pub id: String,
    /// PENDING, SUCCEEDED or FAILED.
    pub status: String,
    pub results: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

async fn ensure_schema(client: &Client) -> Result<(), String> {
    crate::commands::source_index::ensure_once(&client, "memory_events", SCHEMA_SQL).await.map_err(|err| format!("memory events schema: {err}"))
}

/// A new PENDING event for `user_id` in this project; returns its id.
pub async fn create(project_path: &str, user_id: &str) -> Result<String, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let id = format!("evt_{}", uuid::Uuid::new_v4().simple());
    let key = project_key(project_path);
    client
        .execute("INSERT INTO llmwiki_memory_events (id, project_key, user_id) VALUES ($1, $2, $3)", &[&id, &key, &user_id])
        .await
        .map_err(|err| format!("memory event create: {err}"))?;
    let _ = client
        .execute(
            &format!("DELETE FROM llmwiki_memory_events WHERE finished_at < now() - interval '{KEEP_DAYS} days'"),
            &[],
        )
        .await;
    Ok(id)
}

/// Record how a background add ended.
pub async fn finish(id: &str, result: &Result<Vec<MemoryEvent>, String>) -> Result<(), String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let (status, results, error) = match result {
        Ok(events) => ("SUCCEEDED", serde_json::to_string(events).unwrap_or_else(|_| "[]".into()), None),
        Err(err) => ("FAILED", "[]".to_string(), Some(err.clone())),
    };
    client
        .execute(
            "UPDATE llmwiki_memory_events SET status = $2, results = $3::text::jsonb, error = $4, finished_at = now() WHERE id = $1",
            &[&id, &status, &results, &error],
        )
        .await
        .map_err(|err| format!("memory event finish: {err}"))?;
    Ok(())
}

/// The event, if it belongs to this project and to `user_id`.
pub async fn get(project_path: &str, id: &str, user_id: &str) -> Result<Option<MemoryEventStatus>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let row = client
        .query_opt(
            "SELECT id, status, results::text, error, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
             to_char(finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_memory_events WHERE id = $1 AND project_key = $2 AND user_id = $3",
            &[&id, &key, &user_id],
        )
        .await
        .map_err(|err| format!("memory event read: {err}"))?;
    Ok(row.map(|r| MemoryEventStatus {
        id: r.get(0),
        status: r.get(1),
        results: serde_json::from_str(r.get::<_, &str>(2)).unwrap_or(Value::Array(vec![])),
        error: r.get(3),
        created_at: r.get(4),
        finished_at: r.get(5),
    }))
}
