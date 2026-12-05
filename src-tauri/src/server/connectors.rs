//! Managed connectors (dlt integration, phase 2; see plans/dlt-integration.md
//! and plans/in-app-connectors.md): sources configured in the web app that a
//! connector runner (`python -m llmwiki.connector_worker`, started by the
//! server itself when it can, see `connector_runner.rs`) syncs into a project
//! through the same `…/sync/{connector}` API as any dlt pipeline.
//!
//! - Kinds are generic: the runner publishes a catalog (fields, modes, the
//!   probes it answers) and the app builds every form from it. Kinds the
//!   server knows nothing about (a developer's own) work the same way.
//! - The browser lists, saves, deletes, probes and runs connectors of
//!   projects the person can open (`connector_*` bridge commands).
//! - Secret fields are typed in the app, encrypted at rest (`secrets.rs`)
//!   and only ever sent to a runner; a browser sees which are saved, never
//!   their values. `"env:NAME"` values still read the runner's environment.
//! - A runner claims a due connector and acts as its owner, so the owner's
//!   access applies to everything it syncs; it reports the outcome back.

use std::collections::{BTreeMap, BTreeSet};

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
ALTER TABLE llmwiki_connectors ADD COLUMN IF NOT EXISTS secrets bytea;
ALTER TABLE llmwiki_connectors ADD COLUMN IF NOT EXISTS secret_names text[] NOT NULL DEFAULT '{}';
CREATE TABLE IF NOT EXISTS llmwiki_connector_runners (
    worker_id text        PRIMARY KEY,
    kinds     jsonb       NOT NULL DEFAULT '[]'::jsonb,
    info      jsonb       NOT NULL DEFAULT '{}'::jsonb,
    seen_at   timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS llmwiki_connector_probes (
    id           text        PRIMARY KEY,
    project_path text        NOT NULL,
    owner_id     text        NOT NULL,
    kind         text        NOT NULL,
    action       text        NOT NULL,
    config       jsonb       NOT NULL DEFAULT '{}'::jsonb,
    secrets      bytea,
    status       text        NOT NULL DEFAULT 'pending',
    result       jsonb,
    error        text,
    worker_id    text,
    created_at   timestamptz NOT NULL DEFAULT now(),
    finished_at  timestamptz
);
"#;

/// Kinds older runners know without publishing a catalog.
pub const KINDS: &[&str] = &["folder", "rest_api", "sql_database"];
/// A runner that has not checked in for this long is offline.
const RUNNER_ONLINE: &str = "2 minutes";
/// A probe no runner picked up within this many seconds has timed out.
const PROBE_TIMEOUT_SECS: f64 = 90.0;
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
    /// Secret fields saved for this connector (names only, never values).
    pub secrets_saved: Vec<String>,
}

const COLUMNS: &str = "id, project_path, owner_id, name, kind, connector, mode, config::text, schedule_minutes, enabled, run_requested, status, \
    to_char(next_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
    to_char(last_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
    to_char(last_finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), last_error, last_summary::text, secret_names";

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
        secrets_saved: r.get(17),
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
    /// Secret fields typed in the form; an empty value keeps the saved one.
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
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

/// Check and normalise what the browser sent. `spec` is the kind's catalog
/// entry when a runner published one; without it only the kinds older runners
/// know are accepted, checked as before. `saved` names secrets already stored.
pub fn validate(input: &ConnectorInput, spec: Option<&Value>, saved: &BTreeSet<String>) -> Result<(String, String, Value), String> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err("name is required (at most 120 characters)".into());
    }
    if spec.is_none() && !KINDS.contains(&input.kind.as_str()) {
        return Err(format!("unknown connector kind \"{}\": no connector runner offers it (kinds known without a runner: {})", input.kind, KINDS.join(", ")));
    }
    let connector = if input.connector.trim().is_empty() { slug(name) } else { input.connector.trim().to_string() };
    if !crate::commands::source_sync::valid_name(&connector) {
        return Err("connector must be lowercase letters, digits, _ or -".into());
    }
    let default_mode = spec.and_then(|s| s.get("defaultMode")).and_then(Value::as_str).unwrap_or("documents");
    let mode = input.mode.as_deref().unwrap_or(default_mode);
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
    match spec {
        Some(spec) => {
            let mut present: BTreeSet<String> = saved.clone();
            present.extend(input.secrets.iter().filter(|(_, v)| !v.trim().is_empty()).map(|(k, _)| k.clone()));
            validate_fields(spec, &config, &present)?;
        }
        None => validate_legacy(&input.kind, &config)?,
    }
    if has_inline_secret(&config) {
        return Err("type passwords and tokens in the connector's secret fields (they are stored encrypted), or refer to the runner's environment as \"env:NAME\"".into());
    }
    Ok((connector, mode.to_string(), config))
}

/// A field shows (and is required) only when its `showIf` condition holds.
fn field_visible(field: &Value, config: &Value) -> bool {
    let Some(cond) = field.get("showIf") else { return true };
    let Some(other) = cond.get("field").and_then(Value::as_str) else { return true };
    let value = config.get(other).cloned().unwrap_or(Value::Null);
    let value = value.as_str().map(str::to_string).unwrap_or_else(|| if value.is_null() { String::new() } else { value.to_string() });
    cond.get("values").and_then(Value::as_array).is_none_or(|vs| vs.iter().any(|v| v.as_str() == Some(value.as_str())))
}

fn is_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(Value::Object(o)) => o.is_empty(),
        _ => false,
    }
}

/// Check a config against a catalog entry's fields.
pub fn validate_fields(spec: &Value, config: &Value, secrets: &BTreeSet<String>) -> Result<(), String> {
    for field in spec.get("fields").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = field.get("name").and_then(Value::as_str) else { continue };
        let label = field.get("label").and_then(Value::as_str).unwrap_or(name);
        let kind = field.get("type").and_then(Value::as_str).unwrap_or("text");
        let required = field.get("required").and_then(Value::as_bool).unwrap_or(false) && field_visible(field, config);
        let value = config.get(name);
        if kind == "secret" {
            // An env reference in the config is fine; a typed value belongs in secrets.
            if let Some(v) = value.and_then(Value::as_str).filter(|v| !v.trim().is_empty()) {
                if !v.starts_with("env:") {
                    return Err(format!("{label} is a secret: send it in \"secrets\", not in the config"));
                }
            } else if required && !secrets.contains(name) {
                return Err(format!("{label} is required"));
            }
            continue;
        }
        if required && is_empty(value) {
            return Err(format!("{label} is required"));
        }
        let Some(value) = value.filter(|v| !v.is_null()) else { continue };
        match kind {
            "number" if !value.is_number() && !value.as_str().is_some_and(|s| s.trim().parse::<f64>().is_ok()) => {
                return Err(format!("{label} must be a number"));
            }
            "toggle" if !value.is_boolean() => return Err(format!("{label} must be true or false")),
            "list" | "tables" if !value.as_array().is_some_and(|a| a.iter().all(Value::is_string)) => {
                return Err(format!("{label} must be a list of names"));
            }
            "select" | "multiselect" => {
                let allowed: Vec<&str> = field.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(|o| o.get("value").and_then(Value::as_str)).collect();
                let chosen: Vec<&Value> = if kind == "multiselect" {
                    match value.as_array() {
                        Some(items) => items.iter().collect(),
                        None => return Err(format!("{label} must be a list")),
                    }
                } else {
                    vec![value]
                };
                if !allowed.is_empty() && !chosen.iter().all(|v| v.as_str().is_some_and(|v| allowed.contains(&v))) {
                    return Err(format!("{label} must be one of {}", allowed.join(", ")));
                }
            }
            "records" | "json" if !value.is_object() => return Err(format!("{label} must be an object")),
            _ => {}
        }
    }
    Ok(())
}

/// The checks for kinds configured before runners published a catalog.
fn validate_legacy(kind: &str, config: &Value) -> Result<(), String> {
    match kind {
        "folder" if config.get("path").and_then(Value::as_str).is_none_or(|p| p.trim().is_empty()) => {
            Err("a folder connector needs config.path".into())
        }
        "rest_api" if !config.get("client").is_some_and(Value::is_object) || !config.get("resources").is_some_and(Value::is_array) => {
            Err("a REST API connector needs config.client and config.resources (dlt rest_api config)".into())
        }
        "sql_database" => {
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
            Ok(())
        }
        _ => Ok(()),
    }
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

/// Saved secrets of a connector (decrypted), if any.
async fn saved_secrets(client: &crate::commands::source_index::Db, id: &str, project_path: &str) -> Result<BTreeMap<String, String>, String> {
    let row = client
        .query_opt("SELECT secrets FROM llmwiki_connectors WHERE id = $1 AND project_path = $2", &[&id, &project_path])
        .await
        .map_err(|e| db("read connector secrets", e))?;
    match row.and_then(|r| r.get::<_, Option<Vec<u8>>>(0)) {
        Some(sealed) => super::secrets::open(&sealed),
        None => Ok(BTreeMap::new()),
    }
}

/// Secret field names a catalog entry declares.
fn secret_fields(spec: Option<&Value>) -> BTreeSet<String> {
    spec.and_then(|s| s.get("fields")).and_then(Value::as_array).into_iter().flatten()
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("secret"))
        .filter_map(|f| f.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Create (no id) or update a connector of `project_path`, owned by `owner`.
pub async fn save(project_path: &str, owner: &str, input: &ConnectorInput) -> Result<Connector, String> {
    let spec = kind_spec(&input.kind).await?;
    let client = client().await?;
    let existing_id = input.id.as_deref().filter(|s| !s.is_empty());
    let mut secrets = match existing_id {
        Some(id) => saved_secrets(&client, id, project_path).await.unwrap_or_default(),
        None => BTreeMap::new(),
    };
    let (connector, mode, config) = validate(input, spec.as_ref(), &secrets.keys().cloned().collect())?;
    let declared = secret_fields(spec.as_ref());
    for (name, value) in &input.secrets {
        if !declared.is_empty() && !declared.contains(name) {
            return Err(format!("{name} is not a secret field of {}", input.kind));
        }
        if !value.trim().is_empty() {
            secrets.insert(name.clone(), value.clone());
        }
    }
    // A secret replaced by an env reference in the config is no longer kept.
    secrets.retain(|name, _| !config.get(name).and_then(Value::as_str).is_some_and(|v| v.starts_with("env:")));
    let sealed: Option<Vec<u8>> = if secrets.is_empty() { None } else { Some(super::secrets::seal(&secrets)?) };
    let names: Vec<String> = secrets.keys().cloned().collect();
    let config_text = config.to_string();
    let id = match existing_id {
        Some(id) => {
            let n = client
                .execute(
                    "UPDATE llmwiki_connectors SET name = $3, kind = $4, connector = $5, mode = $6, config = $7::text::jsonb, \
                     schedule_minutes = $8, enabled = $9, secrets = $10, secret_names = $11, \
                     next_run_at = CASE WHEN $8 > 0 THEN COALESCE(next_run_at, now()) ELSE NULL END \
                     WHERE id = $1 AND project_path = $2",
                    &[&id, &project_path, &input.name.trim(), &input.kind, &connector, &mode, &config_text, &input.schedule_minutes, &input.enabled, &sealed, &names],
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
                    "INSERT INTO llmwiki_connectors (id, project_path, owner_id, name, kind, connector, mode, config, schedule_minutes, enabled, secrets, secret_names, next_run_at) \
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8::text::jsonb,$9,$10,$11,$12, CASE WHEN $9 > 0 THEN now() ELSE NULL END)",
                    &[&id, &project_path, &owner, &input.name.trim(), &input.kind, &connector, &mode, &config_text, &input.schedule_minutes, &input.enabled, &sealed, &names],
                )
                .await
                .map_err(|e| db("create connector", e))?;
            id
        }
    };
    get(&id).await?.ok_or_else(|| "connector vanished".to_string())
}

/// Replace a connector's config (data intelligence maps tables to entity types).
pub async fn set_config(id: &str, project_path: &str, config: &Value) -> Result<(), String> {
    client()
        .await?
        .execute(
            "UPDATE llmwiki_connectors SET config = $3::text::jsonb WHERE id = $1 AND project_path = $2",
            &[&id, &project_path, &config.to_string()],
        )
        .await
        .map_err(|e| db("update connector config", e))?;
    Ok(())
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
/// never two runs of one connector at once (a silent run expires). Comes
/// with its saved secrets, for the runner only.
pub async fn claim(worker_id: &str) -> Result<Option<(Connector, BTreeMap<String, String>)>, String> {
    let row = client()
        .await?
        .query_opt(
            &format!(
                "UPDATE llmwiki_connectors SET status = 'running', worker_id = $1, run_requested = false, last_run_at = now() \
                 WHERE id = (SELECT id FROM llmwiki_connectors \
                   WHERE enabled AND (run_requested OR (schedule_minutes > 0 AND next_run_at <= now())) \
                   AND (status <> 'running' OR last_run_at < now() - interval '{STALE_AFTER}') \
                   ORDER BY run_requested DESC, next_run_at NULLS FIRST FOR UPDATE SKIP LOCKED LIMIT 1) \
                 RETURNING {COLUMNS}, secrets"
            ),
            &[&worker_id],
        )
        .await
        .map_err(|e| db("claim connector", e))?;
    let Some(row) = row else { return Ok(None) };
    let connector = row_to_connector(&row);
    let secrets = match row.get::<_, Option<Vec<u8>>>(18) {
        Some(sealed) => match super::secrets::open(&sealed) {
            Ok(values) => values,
            Err(e) => {
                // Report it on the connector rather than handing out a run that cannot work.
                finish(&connector.id, false, Some(&e), &json!({})).await?;
                return Ok(None);
            }
        },
        None => BTreeMap::new(),
    };
    Ok(Some((connector, secrets)))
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

// ── Runners and their catalog ──────────────────────────────────────────

/// A runner checking in: the kinds it can run (its catalog) and a little about
/// itself (version, Python, folders it may read). Doubles as its heartbeat.
pub async fn runner_hello(worker_id: &str, kinds: &Value, info: &Value) -> Result<(), String> {
    if worker_id.trim().is_empty() {
        return Err("workerId is required".into());
    }
    let kinds = if kinds.is_array() { kinds.clone() } else { json!([]) };
    let client = client().await?;
    client
        .execute(
            "INSERT INTO llmwiki_connector_runners (worker_id, kinds, info, seen_at) VALUES ($1, $2::text::jsonb, $3::text::jsonb, now()) \
             ON CONFLICT (worker_id) DO UPDATE SET kinds = EXCLUDED.kinds, info = EXCLUDED.info, seen_at = now()",
            &[&worker_id, &kinds.to_string(), &info.to_string()],
        )
        .await
        .map_err(|e| db("record connector runner", e))?;
    // Forget runners gone for a day.
    let _ = client.execute("DELETE FROM llmwiki_connector_runners WHERE seen_at < now() - interval '1 day'", &[]).await;
    Ok(())
}

/// Runners seen recently, newest first: (worker id, kinds, info, seconds since seen).
async fn online_runners() -> Result<Vec<(String, Value, Value, f64)>, String> {
    let rows = client()
        .await?
        .query(
            &format!(
                "SELECT worker_id, kinds::text, info::text, EXTRACT(EPOCH FROM now() - seen_at)::float8 FROM llmwiki_connector_runners \
                 WHERE seen_at > now() - interval '{RUNNER_ONLINE}' ORDER BY seen_at DESC"
            ),
            &[],
        )
        .await
        .map_err(|e| db("list connector runners", e))?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<_, String>(0),
                serde_json::from_str(r.get::<_, &str>(1)).unwrap_or(json!([])),
                serde_json::from_str(r.get::<_, &str>(2)).unwrap_or(json!({})),
                r.get::<_, f64>(3),
            )
        })
        .collect())
}

/// Every kind online runners offer (the newest runner's entry wins).
fn merge_kinds(runners: &[(String, Value, Value, f64)]) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut kinds = Vec::new();
    for (_, list, _, _) in runners {
        for kind in list.as_array().into_iter().flatten() {
            if let Some(id) = kind.get("id").and_then(Value::as_str) {
                if seen.insert(id.to_string()) {
                    kinds.push(kind.clone());
                }
            }
        }
    }
    kinds
}

/// What the app builds its connector forms from: the kinds on offer, and
/// whether a runner is there to run them (and the managed runner's state).
pub async fn catalog() -> Result<Value, String> {
    let runners = online_runners().await?;
    let kinds = merge_kinds(&runners);
    Ok(json!({
        "kinds": kinds,
        "runners": runners.iter().map(|(id, list, info, age)| json!({
            "workerId": id,
            "kinds": list.as_array().map(|a| a.len()).unwrap_or(0),
            "info": info,
            "secondsAgo": age.round(),
        })).collect::<Vec<_>>(),
        "online": !runners.is_empty(),
        "managed": super::connector_runner::status(),
    }))
}

/// One kind's catalog entry, when a runner offers it.
pub async fn kind_spec(kind: &str) -> Result<Option<Value>, String> {
    let runners = online_runners().await?;
    Ok(merge_kinds(&runners).into_iter().find(|k| k.get("id").and_then(Value::as_str) == Some(kind)))
}

// ── Probes: short questions a runner answers for the form ──────────────

/// Actions a probe may ask for.
pub const PROBE_ACTIONS: &[&str] = &["test", "discover", "browse"];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeInput {
    pub kind: String,
    pub action: String,
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    /// Use this saved connector's secrets for fields not typed again.
    #[serde(default)]
    pub connector_id: Option<String>,
}

/// Queue a probe; the form polls [`probe_result`] for the answer.
pub async fn probe_create(project_path: &str, owner: &str, input: &ProbeInput) -> Result<String, String> {
    if !PROBE_ACTIONS.contains(&input.action.as_str()) {
        return Err(format!("action must be one of {}", PROBE_ACTIONS.join(", ")));
    }
    let spec = kind_spec(&input.kind).await?;
    if spec.is_none() && !KINDS.contains(&input.kind.as_str()) {
        return Err(format!("no connector runner offers \"{}\"", input.kind));
    }
    let config = if input.config.is_object() { input.config.clone() } else { json!({}) };
    let client = client().await?;
    let mut secrets = match input.connector_id.as_deref().filter(|s| !s.is_empty()) {
        Some(id) => saved_secrets(&client, id, project_path).await?,
        None => BTreeMap::new(),
    };
    for (name, value) in &input.secrets {
        if !value.trim().is_empty() {
            secrets.insert(name.clone(), value.clone());
        }
    }
    let sealed: Option<Vec<u8>> = if secrets.is_empty() { None } else { Some(super::secrets::seal(&secrets)?) };
    let _ = client.execute("DELETE FROM llmwiki_connector_probes WHERE created_at < now() - interval '1 hour'", &[]).await;
    let id = format!("prb_{}", uuid::Uuid::new_v4().simple());
    client
        .execute(
            "INSERT INTO llmwiki_connector_probes (id, project_path, owner_id, kind, action, config, secrets) VALUES ($1,$2,$3,$4,$5,$6::text::jsonb,$7)",
            &[&id, &project_path, &owner, &input.kind, &input.action, &config.to_string(), &sealed],
        )
        .await
        .map_err(|e| db("create probe", e))?;
    Ok(id)
}

/// A probe's state: `pending`, `running`, `ok` (with `result`), `failed`
/// (with `error`) or `timeout` when no runner answered.
pub async fn probe_result(id: &str, project_path: &str) -> Result<Option<Value>, String> {
    let row = client()
        .await?
        .query_opt(
            "SELECT status, result::text, error, EXTRACT(EPOCH FROM now() - created_at)::float8 FROM llmwiki_connector_probes WHERE id = $1 AND project_path = $2",
            &[&id, &project_path],
        )
        .await
        .map_err(|e| db("read probe", e))?;
    let Some(row) = row else { return Ok(None) };
    let mut status: String = row.get(0);
    let mut error: Option<String> = row.get(2);
    let age: f64 = row.get(3);
    if (status == "pending" || status == "running") && age > PROBE_TIMEOUT_SECS {
        let was_running = status == "running";
        status = "timeout".into();
        error = Some(if was_running { "The connector runner did not finish in time." } else { "No connector runner answered. Check Settings → Connectors → Runner." }.into());
    }
    Ok(Some(json!({
        "id": id,
        "status": status,
        "result": row.get::<_, Option<&str>>(1).and_then(|s| serde_json::from_str::<Value>(s).ok()),
        "error": error,
    })))
}

/// The oldest waiting probe, for a runner, with its secrets.
pub async fn probe_claim(worker_id: &str) -> Result<Option<Value>, String> {
    let row = client()
        .await?
        .query_opt(
            &format!(
                "UPDATE llmwiki_connector_probes SET status = 'running', worker_id = $1 \
                 WHERE id = (SELECT id FROM llmwiki_connector_probes WHERE status = 'pending' \
                   AND created_at > now() - make_interval(secs => {PROBE_TIMEOUT_SECS}) ORDER BY created_at FOR UPDATE SKIP LOCKED LIMIT 1) \
                 RETURNING id, kind, action, config::text, secrets"
            ),
            &[&worker_id],
        )
        .await
        .map_err(|e| db("claim probe", e))?;
    let Some(row) = row else { return Ok(None) };
    let id: String = row.get(0);
    let secrets = match row.get::<_, Option<Vec<u8>>>(4) {
        Some(sealed) => match super::secrets::open(&sealed) {
            Ok(values) => values,
            Err(e) => {
                probe_finish(&id, false, &Value::Null, Some(&e)).await?;
                return Ok(None);
            }
        },
        None => BTreeMap::new(),
    };
    Ok(Some(json!({
        "id": id,
        "kind": row.get::<_, String>(1),
        "action": row.get::<_, String>(2),
        "config": serde_json::from_str::<Value>(row.get::<_, &str>(3)).unwrap_or(json!({})),
        "secrets": secrets,
    })))
}

/// A runner's answer to a probe. The secrets are dropped once answered.
pub async fn probe_finish(id: &str, ok: bool, result: &Value, error: Option<&str>) -> Result<(), String> {
    let status = if ok { "ok" } else { "failed" };
    let result_text = if result.is_null() { None } else { Some(result.to_string()) };
    client()
        .await?
        .execute(
            "UPDATE llmwiki_connector_probes SET status = $2, result = $3::text::jsonb, error = $4, secrets = NULL, finished_at = now() WHERE id = $1",
            &[&id, &status, &result_text, &error],
        )
        .await
        .map_err(|e| db("finish probe", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(kind: &str, config: Value) -> ConnectorInput {
        ConnectorInput { name: "Team Handbook!".into(), kind: kind.into(), config, ..Default::default() }
    }

    fn legacy(input: &ConnectorInput) -> Result<(String, String, Value), String> {
        validate(input, None, &BTreeSet::new())
    }

    #[test]
    fn connectors_are_validated_and_named() {
        assert_eq!(slug("Team Handbook!"), "team-handbook");
        let (connector, mode, _) = legacy(&input("folder", json!({"path": "/srv/handbook"}))).unwrap();
        assert_eq!((connector.as_str(), mode.as_str()), ("team-handbook", "documents"));
        assert!(legacy(&input("folder", json!({}))).unwrap_err().contains("config.path"));
        assert!(legacy(&input("notion", json!({}))).unwrap_err().contains("unknown connector kind"));
        assert!(legacy(&input("rest_api", json!({"client": {"base_url": "https://api.x"}}))).is_err());
        let api = json!({"client": {"base_url": "https://api.x", "auth": {"token": "env:X_TOKEN"}}, "resources": ["issues"]});
        assert!(legacy(&input("rest_api", api)).is_ok(), "secrets by env reference are fine");
        let pasted = json!({"client": {"base_url": "https://api.x", "auth": {"token": "ghp_secret123"}}, "resources": ["issues"]});
        assert!(legacy(&input("rest_api", pasted)).unwrap_err().contains("secret fields"), "pasted secrets are refused");
        assert!(legacy(&ConnectorInput { schedule_minutes: -1, ..input("folder", json!({"path": "/x"})) }).is_err());
        assert!(legacy(&ConnectorInput { mode: Some("records".into()), ..input("folder", json!({"path": "/x"})) }).is_ok());
        assert!(legacy(&ConnectorInput { mode: Some("graph".into()), ..input("folder", json!({"path": "/x"})) }).is_err());
        assert!(legacy(&input("sql_database", json!({"connection": "env:CRM_DB_URL", "tables": ["customers", "orders"]}))).is_ok());
        assert!(legacy(&input("sql_database", json!({"connection": "postgresql://u:secret@h/db"}))).is_err(), "never a pasted connection string");
        assert!(legacy(&input("sql_database", json!({"connection": "env:CRM_DB_URL", "tables": "customers"}))).is_err());
        assert!(legacy(&input("sql_database", json!({}))).is_err());
    }

    fn sql_spec() -> Value {
        json!({
            "id": "sql_database", "defaultMode": "records",
            "fields": [
                {"name": "engine", "type": "select", "required": true, "options": [{"value": "postgres"}, {"value": "sqlite"}, {"value": "url"}]},
                {"name": "host", "type": "text", "required": true, "showIf": {"field": "engine", "values": ["postgres"]}},
                {"name": "password", "type": "secret", "showIf": {"field": "engine", "values": ["postgres"]}},
                {"name": "url", "label": "Connection URL", "type": "secret", "required": true, "showIf": {"field": "engine", "values": ["url"]}},
                {"name": "port", "type": "number"},
                {"name": "tables", "type": "tables"}
            ]
        })
    }

    #[test]
    fn catalog_kinds_are_validated_from_their_fields() {
        let spec = sql_spec();
        let none = BTreeSet::new();
        let pg = |config: Value| ConnectorInput { name: "Shop".into(), kind: "sql_database".into(), config, ..Default::default() };
        let (_, mode, _) = validate(&pg(json!({"engine": "postgres", "host": "db"})), Some(&spec), &none).unwrap();
        assert_eq!(mode, "records", "the kind's default mode");
        assert!(validate(&pg(json!({"engine": "postgres"})), Some(&spec), &none).unwrap_err().contains("host is required"));
        assert!(validate(&pg(json!({"engine": "sqlite"})), Some(&spec), &none).is_ok(), "hidden fields are not required");
        assert!(validate(&pg(json!({"engine": "oracle"})), Some(&spec), &none).unwrap_err().contains("must be one of"));
        assert!(validate(&pg(json!({"engine": "url"})), Some(&spec), &none).unwrap_err().contains("Connection URL is required"));
        let typed = ConnectorInput { secrets: [("url".to_string(), "postgresql://u:p@h/db".to_string())].into(), ..pg(json!({"engine": "url"})) };
        assert!(validate(&typed, Some(&spec), &none).is_ok(), "a typed secret satisfies it");
        let saved: BTreeSet<String> = ["url".to_string()].into();
        assert!(validate(&pg(json!({"engine": "url"})), Some(&spec), &saved).is_ok(), "so does a saved one");
        assert!(validate(&pg(json!({"engine": "url", "url": "env:SHOP_DB"})), Some(&spec), &none).is_ok(), "or an env reference");
        assert!(validate(&pg(json!({"engine": "postgres", "host": "db", "password": "hunter2"})), Some(&spec), &none).unwrap_err().contains("is a secret"));
        assert!(validate(&pg(json!({"engine": "postgres", "host": "db", "port": "x"})), Some(&spec), &none).unwrap_err().contains("number"));
        assert!(validate(&pg(json!({"engine": "postgres", "host": "db", "tables": "orders"})), Some(&spec), &none).unwrap_err().contains("list"));
        let custom = json!({"id": "hubspot", "fields": [{"name": "portal", "type": "text", "required": true}]});
        let hub = ConnectorInput { name: "CRM".into(), kind: "hubspot".into(), config: json!({"portal": "42"}), ..Default::default() };
        assert!(validate(&hub, Some(&custom), &none).is_ok(), "a developer's own kind works the same way");
        assert!(legacy(&hub).unwrap_err().contains("no connector runner offers it"));
    }
}
