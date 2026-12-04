//! Managed connectors (dlt integration, phase 2; see plans/dlt-integration.md):
//! sources configured in the web app that a Python connector worker
//! (`python -m llmwiki.connector_worker`) runs on a schedule, syncing into a
//! project through the same `…/sync/{connector}` API as any dlt pipeline.
//!
//! - The browser lists, saves, deletes and runs connectors of projects the
//!   person can open (`connector_*` bridge commands); saving needs write access.
//! - The worker claims a due connector and acts as its owner, so the owner's
//!   access applies to everything it syncs; it reports the outcome back.
//! - Secrets are never stored here: a config value `"env:NAME"` is read from
//!   the worker's environment, as the server's own model keys are.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands::tenancy;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_connectors (
    id               text        PRIMARY KEY,
    project_path     text        NOT NULL,
    owner_id         text        NOT NULL,
    name             text        NOT NULL,
    kind             text        NOT NULL,
    connector        text        NOT NULL,
    mode             text        NOT NULL DEFAULT 'documents',
    config           jsonb       NOT NULL DEFAULT '{}'::jsonb,
    schedule_minutes integer     NOT NULL DEFAULT 0,
    enabled          boolean     NOT NULL DEFAULT true,
    run_requested    boolean     NOT NULL DEFAULT false,
    next_run_at      timestamptz,
    status           text        NOT NULL DEFAULT 'idle',
    worker_id        text,
    last_run_at      timestamptz,
    last_finished_at timestamptz,
    last_error       text,
    last_summary     jsonb,
    created_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_connectors_project ON llmwiki_connectors (project_path);
"#;

/// Kinds the connector worker knows how to run.
pub const KINDS: &[&str] = &["folder", "rest_api", "sql_database"];
/// A run silent for this long is considered dead and may be claimed again.
const STALE_AFTER: &str = "2 hours";

async fn client() -> Result<crate::commands::source_index::Db, String> {
    let client = tenancy::schema_ready().await?;
    crate::commands::source_index::ensure_once(&client, "connectors", SCHEMA_SQL).await.map_err(|e| format!("connectors schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Connector {
    pub id: String,
    pub project_path: String,
    pub owner_id: String,
    pub name: String,
    pub kind: String,
    pub connector: String,
    pub mode: String,
    pub config: Value,
    pub schedule_minutes: i32,
    pub enabled: bool,
    pub run_requested: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<Value>,
}

const COLUMNS: &str = "id, project_path, owner_id, name, kind, connector, mode, config::text, schedule_minutes, enabled, run_requested, status, \
    to_char(next_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
    to_char(last_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
    to_char(last_finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), last_error, last_summary::text";

fn row_to_connector(r: &tokio_postgres::Row) -> Connector {
    Connector {
        id: r.get(0),
        project_path: r.get(1),
        owner_id: r.get(2),
        name: r.get(3),
        kind: r.get(4),
        connector: r.get(5),
        mode: r.get(6),
        config: serde_json::from_str(r.get::<_, &str>(7)).unwrap_or(Value::Null),
        schedule_minutes: r.get(8),
        enabled: r.get(9),
        run_requested: r.get(10),
        status: r.get(11),
        next_run_at: r.get(12),
        last_run_at: r.get(13),
        last_finished_at: r.get(14),
        last_error: r.get(15),
        last_summary: r.get::<_, Option<&str>>(16).and_then(|s| serde_json::from_str(s).ok()),
    }
}

/// What the browser sends to create or update a connector.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub kind: String,
    /// Source name for the sync API; derived from the name when empty.
    #[serde(default)]
    pub connector: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub config: Value,
    /// 0 = run only on demand.
    #[serde(default)]
    pub schedule_minutes: i32,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// "Team Handbook" → "team-handbook" (the sync API's connector name rules).
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(64).collect()
}

/// Check and normalise what the browser sent.
pub fn validate(input: &ConnectorInput) -> Result<(String, String, Value), String> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err("name is required (at most 120 characters)".into());
    }
    if !KINDS.contains(&input.kind.as_str()) {
        return Err(format!("kind must be one of {}", KINDS.join(", ")));
    }
    let connector = if input.connector.trim().is_empty() { slug(name) } else { input.connector.trim().to_string() };
    if !crate::commands::source_sync::valid_name(&connector) {
        return Err("connector must be lowercase letters, digits, _ or -".into());
    }
    let mode = input.mode.as_deref().unwrap_or("documents");
    if !["documents", "messages", "records"].contains(&mode) {
        return Err("mode must be documents, messages or records".into());
    }
    if !(0..=60 * 24 * 31).contains(&input.schedule_minutes) {
        return Err("schedule must be between 0 (manual) and 31 days".into());
    }
    let config = if input.config.is_null() { json!({}) } else { input.config.clone() };
    if !config.is_object() {
        return Err("config must be an object".into());
    }
    match input.kind.as_str() {
        "folder" if config.get("path").and_then(Value::as_str).is_none_or(|p| p.trim().is_empty()) => {
            return Err("a folder connector needs config.path".into());
        }
        "rest_api" if !config.get("client").is_some_and(Value::is_object) || !config.get("resources").is_some_and(Value::is_array) => {
            return Err("a REST API connector needs config.client and config.resources (dlt rest_api config)".into());
        }
        "sql_database" => {
            // The connection string holds a password: it always lives in the worker's environment.
            let connection = config.get("connection").and_then(Value::as_str).unwrap_or("").trim();
            let env = connection.strip_prefix("env:").map(str::trim).unwrap_or("");
            if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err("a SQL database connector needs config.connection as \"env:NAME\" (the connection string is set on the connector worker)".into());
            }
            if let Some(tables) = config.get("tables") {
                if !tables.as_array().is_some_and(|t| t.iter().all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))) {
                    return Err("config.tables must be a list of table names".into());
                }
            }
            if config.get("schema").is_some_and(|s| !s.is_string()) {
                return Err("config.schema must be a schema name".into());
            }
        }
        _ => {}
    }
    if has_inline_secret(&config) {
        return Err("put secrets in the worker's environment and refer to them as \"env:NAME\"".into());
    }
    Ok((connector, mode.to_string(), config))
}

/// A config value that looks like a pasted credential (rather than "env:NAME").
fn has_inline_secret(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(k, v)| {
            let key = k.to_lowercase();
            let secret_key = ["token", "password", "secret", "api_key", "apikey", "client_secret"].iter().any(|s| key == *s || key.ends_with(s));
            (secret_key && v.as_str().is_some_and(|s| !s.is_empty() && !s.starts_with("env:"))) || has_inline_secret(v)
        }),
        Value::Array(items) => items.iter().any(has_inline_secret),
        _ => false,
    }
}

pub async fn list(project_path: &str) -> Result<Vec<Connector>, String> {
    let rows = client()
        .await?
        .query(&format!("SELECT {COLUMNS} FROM llmwiki_connectors WHERE project_path = $1 ORDER BY created_at"), &[&project_path])
        .await
        .map_err(|e| db("list connectors", e))?;
    Ok(rows.iter().map(row_to_connector).collect())
}

pub async fn get(id: &str) -> Result<Option<Connector>, String> {
    let row = client()
        .await?
        .query_opt(&format!("SELECT {COLUMNS} FROM llmwiki_connectors WHERE id = $1"), &[&id])
        .await
        .map_err(|e| db("get connector", e))?;
    Ok(row.as_ref().map(row_to_connector))
}

/// Create (no id) or update a connector of `project_path`, owned by `owner`.
pub async fn save(project_path: &str, owner: &str, input: &ConnectorInput) -> Result<Connector, String> {
    let (connector, mode, config) = validate(input)?;
    let client = client().await?;
    let config_text = config.to_string();
    let id = match input.id.as_deref().filter(|s| !s.is_empty()) {
        Some(id) => {
            let n = client
                .execute(
                    "UPDATE llmwiki_connectors SET name = $3, kind = $4, connector = $5, mode = $6, config = $7::text::jsonb, \
                     schedule_minutes = $8, enabled = $9, \
                     next_run_at = CASE WHEN $8 > 0 THEN COALESCE(next_run_at, now()) ELSE NULL END \
                     WHERE id = $1 AND project_path = $2",
                    &[&id, &project_path, &input.name.trim(), &input.kind, &connector, &mode, &config_text, &input.schedule_minutes, &input.enabled],
                )
                .await
                .map_err(|e| db("update connector", e))?;
            if n == 0 {
                return Err(format!("Unknown connector: {id}"));
            }
            id.to_string()
        }
        None => {
            let id = format!("con_{}", uuid::Uuid::new_v4().simple());
            client
                .execute(
                    "INSERT INTO llmwiki_connectors (id, project_path, owner_id, name, kind, connector, mode, config, schedule_minutes, enabled, next_run_at) \
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8::text::jsonb,$9,$10, CASE WHEN $9 > 0 THEN now() ELSE NULL END)",
                    &[&id, &project_path, &owner, &input.name.trim(), &input.kind, &connector, &mode, &config_text, &input.schedule_minutes, &input.enabled],
                )
                .await
                .map_err(|e| db("create connector", e))?;
            id
        }
    };
    get(&id).await?.ok_or_else(|| "connector vanished".to_string())
}

pub async fn delete(id: &str, project_path: &str) -> Result<bool, String> {
    let n = client()
        .await?
        .execute("DELETE FROM llmwiki_connectors WHERE id = $1 AND project_path = $2", &[&id, &project_path])
        .await
        .map_err(|e| db("delete connector", e))?;
    Ok(n > 0)
}

/// Ask for a run now (the worker picks it up on its next poll).
pub async fn request_run(id: &str, project_path: &str) -> Result<bool, String> {
    let n = client()
        .await?
        .execute("UPDATE llmwiki_connectors SET run_requested = true WHERE id = $1 AND project_path = $2", &[&id, &project_path])
        .await
        .map_err(|e| db("run connector", e))?;
    Ok(n > 0)
}

/// The next due connector for a worker: asked for, or its schedule has come;
/// never two runs of one connector at once (a silent run expires).
pub async fn claim(worker_id: &str) -> Result<Option<Connector>, String> {
    let row = client()
        .await?
        .query_opt(
            &format!(
                "UPDATE llmwiki_connectors SET status = 'running', worker_id = $1, run_requested = false, last_run_at = now() \
                 WHERE id = (SELECT id FROM llmwiki_connectors \
                   WHERE enabled AND (run_requested OR (schedule_minutes > 0 AND next_run_at <= now())) \
                   AND (status <> 'running' OR last_run_at < now() - interval '{STALE_AFTER}') \
                   ORDER BY run_requested DESC, next_run_at NULLS FIRST FOR UPDATE SKIP LOCKED LIMIT 1) \
                 RETURNING {COLUMNS}"
            ),
            &[&worker_id],
        )
        .await
        .map_err(|e| db("claim connector", e))?;
    Ok(row.as_ref().map(row_to_connector))
}

/// Record how a run ended and schedule the next one.
pub async fn finish(id: &str, ok: bool, error: Option<&str>, summary: &Value) -> Result<(), String> {
    let status = if ok { "ok" } else { "failed" };
    client()
        .await?
        .execute(
            "UPDATE llmwiki_connectors SET status = $2, last_error = $3, last_summary = $4::text::jsonb, last_finished_at = now(), worker_id = NULL, \
             next_run_at = CASE WHEN schedule_minutes > 0 THEN now() + make_interval(mins => schedule_minutes) ELSE NULL END \
             WHERE id = $1",
            &[&id, &status, &error, &summary.to_string()],
        )
        .await
        .map_err(|e| db("finish connector", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(kind: &str, config: Value) -> ConnectorInput {
        ConnectorInput { name: "Team Handbook!".into(), kind: kind.into(), config, ..Default::default() }
    }

    #[test]
    fn connectors_are_validated_and_named() {
        assert_eq!(slug("Team Handbook!"), "team-handbook");
        let (connector, mode, _) = validate(&input("folder", json!({"path": "/srv/handbook"}))).unwrap();
        assert_eq!((connector.as_str(), mode.as_str()), ("team-handbook", "documents"));
        assert!(validate(&input("folder", json!({}))).unwrap_err().contains("config.path"));
        assert!(validate(&input("notion", json!({}))).unwrap_err().contains("kind must be"));
        assert!(validate(&input("rest_api", json!({"client": {"base_url": "https://api.x"}}))).is_err());
        let api = json!({"client": {"base_url": "https://api.x", "auth": {"token": "env:X_TOKEN"}}, "resources": ["issues"]});
        assert!(validate(&input("rest_api", api)).is_ok(), "secrets by env reference are fine");
        let pasted = json!({"client": {"base_url": "https://api.x", "auth": {"token": "ghp_secret123"}}, "resources": ["issues"]});
        assert!(validate(&input("rest_api", pasted)).unwrap_err().contains("env:NAME"), "pasted secrets are refused");
        assert!(validate(&ConnectorInput { schedule_minutes: -1, ..input("folder", json!({"path": "/x"})) }).is_err());
        assert!(validate(&ConnectorInput { mode: Some("records".into()), ..input("folder", json!({"path": "/x"})) }).is_ok());
        assert!(validate(&ConnectorInput { mode: Some("graph".into()), ..input("folder", json!({"path": "/x"})) }).is_err());
        assert!(validate(&input("sql_database", json!({"connection": "env:CRM_DB_URL", "tables": ["customers", "orders"]}))).is_ok());
        assert!(validate(&input("sql_database", json!({"connection": "postgresql://u:secret@h/db"}))).is_err(), "never a pasted connection string");
        assert!(validate(&input("sql_database", json!({"connection": "env:CRM_DB_URL", "tables": "customers"}))).is_err());
        assert!(validate(&input("sql_database", json!({}))).is_err());
    }
}
