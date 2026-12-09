//! Neo4j Community beside the server: the knowledge graph, queryable with
//! Cypher (plans/memory-graph-research.md §9).
//!
//! - **Starts with the server.** `LLM_WIKI_NEO4J` unset or `managed`: the
//!   server runs Neo4j Community in Docker (container `llmwiki-neo4j`, image
//!   `LLM_WIKI_NEO4J_IMAGE`, default `neo4j:5`), its ports bound to
//!   127.0.0.1, its data under the data folder, with a password generated
//!   once (`<data>/neo4j/password`). The container keeps running when the
//!   server stops, like Postgres. A URL (`http://neo4j:7474`, with
//!   `LLM_WIKI_NEO4J_USER` / `LLM_WIKI_NEO4J_PASSWORD`) uses a Neo4j run
//!   elsewhere (Docker Compose, a VM). `off` turns it off.
//! - **Postgres stays the source of truth.** Neo4j holds a copy of the
//!   projects that opt in, refreshed every `LLM_WIKI_NEO4J_SYNC_SECONDS`
//!   (default 300) when their graph changed: only what changed since the
//!   last sync, checked by counts against Postgres (a mismatch, or a day
//!   since the last full copy, copies in full). "Sync now" copies in full. Only the shared
//!   graph is copied: entities and current facts with no `acl` (facts
//!   learned from one person's chats stay out). Each entity is `:Entity`
//!   plus its type (`:Person`, `:Customer`); each fact a relationship typed
//!   by its predicate (`PLACES`), or to a `:Value` node for literal values.
//!   Every element carries `project` and `pg_id`.
//! - **Cypher is read-only and for org admins**, on an installation with one
//!   organization: Neo4j Community has no per-user security, so anyone who
//!   can query it can read every synced project.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::ServerConfig;
use crate::commands::source_index::{active_client, ensure_once, project_key};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_neo4j_projects (
    project_key    text        PRIMARY KEY,
    org_id         text        NOT NULL DEFAULT '',
    enabled        boolean     NOT NULL DEFAULT false,
    fingerprint    text        NOT NULL DEFAULT '',
    last_synced_at timestamptz,
    nodes          bigint      NOT NULL DEFAULT 0,
    relationships  bigint      NOT NULL DEFAULT 0,
    error          text        NOT NULL DEFAULT '',
    updated_by     text        NOT NULL DEFAULT '',
    updated_at     timestamptz NOT NULL DEFAULT now()
);
-- Incremental sync: changes after `watermark` (Postgres time when the last
-- sync started) are copied; a full copy at least every LLM_WIKI_NEO4J_FULL_HOURS.
ALTER TABLE llmwiki_neo4j_projects ADD COLUMN IF NOT EXISTS watermark text NOT NULL DEFAULT '';
ALTER TABLE llmwiki_neo4j_projects ADD COLUMN IF NOT EXISTS full_synced_at timestamptz;
"#;

/// Rows per Cypher statement when copying.
const BATCH: i64 = 2000;
/// Rows a console query returns at most.
const MAX_ROWS: usize = 500;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

#[derive(Clone)]
struct Conn {
    base: String,
    user: String,
    password: String,
}

#[derive(Clone, Default)]
struct Status {
    mode: String,
    state: String,
    message: String,
    browser: Option<String>,
}

fn status_cell() -> &'static Mutex<Status> {
    static S: OnceLock<Mutex<Status>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn conn_cell() -> &'static Mutex<Option<Conn>> {
    static C: OnceLock<Mutex<Option<Conn>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

fn set_status(state: &str, message: impl Into<String>) {
    let mut s = status_cell().lock().unwrap_or_else(|e| e.into_inner());
    s.state = state.to_string();
    s.message = message.into();
}

fn conn() -> Result<Conn, String> {
    conn_cell().lock().unwrap_or_else(|e| e.into_inner()).clone().ok_or_else(|| {
        let s = status_cell().lock().unwrap_or_else(|e| e.into_inner()).clone();
        if s.message.is_empty() { "Neo4j is not running".to_string() } else { s.message }
    })
}

fn ready() -> bool {
    status_cell().lock().unwrap_or_else(|e| e.into_inner()).state == "ready"
}

// ── Starting Neo4j ──────────────────────────────────────────────────────

/// Start (or connect to) Neo4j in the background, then keep synced
/// projects fresh. Returns at once.
pub fn start(config: &Arc<ServerConfig>) {
    let mode = env("LLM_WIKI_NEO4J").unwrap_or_else(|| "managed".into());
    // A bare "host:port" (as Render's fromService gives) is an HTTP address.
    let mode = if !mode.contains("://") && mode.contains(':') { format!("http://{mode}") } else { mode };
    status_cell().lock().unwrap_or_else(|e| e.into_inner()).mode = if mode.starts_with("http") { "external".into() } else { mode.to_lowercase() };
    if matches!(mode.to_lowercase().as_str(), "off" | "0" | "false" | "no") {
        set_status("off", "Turned off (LLM_WIKI_NEO4J=off).");
        return;
    }
    let config = config.clone();
    std::thread::spawn(move || {
        let started = if mode.starts_with("http://") || mode.starts_with("https://") {
            Ok(Conn {
                base: mode.trim_end_matches('/').to_string(),
                user: env("LLM_WIKI_NEO4J_USER").unwrap_or_else(|| "neo4j".into()),
                password: env("LLM_WIKI_NEO4J_PASSWORD").unwrap_or_default(),
            })
        } else {
            start_managed(&config.data_dir)
        };
        let conn = match started {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[neo4j] {e}");
                set_status("unavailable", e);
                return;
            }
        };
        *conn_cell().lock().unwrap_or_else(|e| e.into_inner()) = Some(conn);
        set_status("starting", "Waiting for Neo4j to accept queries…");
        let mut last = String::new();
        for _ in 0..90 {
            match super::block_on(run(&[("RETURN 1".into(), json!({}))], true)) {
                Ok(_) => {
                    set_status("ready", "");
                    eprintln!("[neo4j] ready");
                    break;
                }
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        if !ready() {
            eprintln!("[neo4j] not reachable: {last}");
            set_status("unavailable", format!("Neo4j did not answer: {last}"));
            return;
        }
        if let Err(e) = super::block_on(ensure_graph_schema()) {
            eprintln!("[neo4j] schema: {e}");
        }
        sync_loop();
    });
}

fn docker(args: &[&str]) -> Result<String, String> {
    let out = Command::new("docker").args(args).stdin(Stdio::null()).output().map_err(|e| format!("Docker is needed to run Neo4j ({e}); install Docker, or set LLM_WIKI_NEO4J to a Neo4j URL or to off"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// The managed container: created on first start, started if stopped.
fn start_managed(data_dir: &Path) -> Result<Conn, String> {
    let dir = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf()).join("neo4j");
    std::fs::create_dir_all(dir.join("data")).map_err(|e| format!("Neo4j folder {}: {e}", dir.display()))?;
    let password = read_or_make_password(&dir)?;
    let name = env("LLM_WIKI_NEO4J_CONTAINER").unwrap_or_else(|| "llmwiki-neo4j".into());
    let image = env("LLM_WIKI_NEO4J_IMAGE").unwrap_or_else(|| "neo4j:5".into());
    let http_port = env("LLM_WIKI_NEO4J_HTTP_PORT").unwrap_or_else(|| "7474".into());
    let bolt_port = env("LLM_WIKI_NEO4J_BOLT_PORT").unwrap_or_else(|| "7687".into());
    set_status("starting", format!("Starting Neo4j ({image}) in Docker…"));
    match docker(&["inspect", "-f", "{{.State.Running}}", &name]) {
        Ok(running) if running == "true" => {}
        Ok(_) => {
            docker(&["start", &name]).map_err(|e| format!("Could not start the Neo4j container {name}: {e}"))?;
        }
        Err(_) => {
            // The password goes in a file only Docker reads, not on the command line.
            let env_file = dir.join(".env.start");
            write_private(
                &env_file,
                &format!(
                    "NEO4J_AUTH=neo4j/{password}\nNEO4J_server_memory_heap_max__size={}\nNEO4J_server_memory_pagecache_size={}\nNEO4J_dbms_usage__report_enabled=false\n",
                    env("LLM_WIKI_NEO4J_HEAP").unwrap_or_else(|| "1G".into()),
                    env("LLM_WIKI_NEO4J_PAGECACHE").unwrap_or_else(|| "512M".into()),
                ),
            )?;
            let volume = format!("{}:/data", dir.join("data").display());
            let result = docker(&[
                "run", "-d", "--name", &name, "--restart", "unless-stopped", "--label", "llm-wiki=neo4j",
                "-p", &format!("127.0.0.1:{http_port}:7474"), "-p", &format!("127.0.0.1:{bolt_port}:7687"),
                "-v", &volume, "--env-file", &env_file.to_string_lossy(), &image,
            ]);
            let _ = std::fs::remove_file(&env_file);
            result.map_err(|e| format!("Could not create the Neo4j container {name} from {image}: {e}"))?;
            eprintln!("[neo4j] created container {name} from {image}");
        }
    }
    status_cell().lock().unwrap_or_else(|e| e.into_inner()).browser = Some(format!("http://127.0.0.1:{http_port}"));
    Ok(Conn { base: format!("http://127.0.0.1:{http_port}"), user: "neo4j".into(), password })
}

fn read_or_make_password(dir: &Path) -> Result<String, String> {
    let file = dir.join("password");
    if let Ok(p) = std::fs::read_to_string(&file) {
        if !p.trim().is_empty() {
            return Ok(p.trim().to_string());
        }
    }
    let password = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    write_private(&file, &password)?;
    Ok(password)
}

fn write_private(path: &PathBuf, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

// ── Cypher over HTTP ────────────────────────────────────────────────────

fn http() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| reqwest::Client::builder().timeout(Duration::from_secs(60)).build().expect("http client"))
}

/// Run statements in one transaction (Neo4j's HTTP API). `read` asks Neo4j
/// to refuse writes. The result of each statement, in order.
async fn run(statements: &[(String, Value)], read: bool) -> Result<Vec<Value>, String> {
    run_with(statements, read, &["row"]).await
}

async fn run_with(statements: &[(String, Value)], read: bool, contents: &[&str]) -> Result<Vec<Value>, String> {
    let c = conn()?;
    let body = json!({ "statements": statements.iter().map(|(s, p)| json!({ "statement": s, "parameters": p, "resultDataContents": contents })).collect::<Vec<_>>() });
    let mut req = http().post(format!("{}/db/neo4j/tx/commit", c.base)).basic_auth(&c.user, Some(&c.password)).json(&body);
    if read {
        req = req.header("Access-Mode", "READ");
    }
    let resp = req.send().await.map_err(|e| format!("Neo4j: {e}"))?;
    let status = resp.status();
    let answer: Value = resp.json().await.map_err(|e| format!("Neo4j answered {status}: {e}"))?;
    if let Some(err) = answer.get("errors").and_then(Value::as_array).and_then(|e| e.first()) {
        return Err(err.get("message").and_then(Value::as_str).unwrap_or("Neo4j error").to_string());
    }
    if !status.is_success() {
        return Err(format!("Neo4j answered {status}"));
    }
    Ok(answer.get("results").and_then(Value::as_array).cloned().unwrap_or_default())
}

async fn ensure_graph_schema() -> Result<(), String> {
    let stmts = [
        "CREATE CONSTRAINT llmwiki_entity_pg IF NOT EXISTS FOR (n:Entity) REQUIRE n.pg_id IS UNIQUE",
        "CREATE CONSTRAINT llmwiki_value_key IF NOT EXISTS FOR (v:Value) REQUIRE v.key IS UNIQUE",
        "CREATE INDEX llmwiki_entity_project IF NOT EXISTS FOR (n:Entity) ON (n.project)",
        "CREATE INDEX llmwiki_entity_name IF NOT EXISTS FOR (n:Entity) ON (n.name)",
        "CREATE INDEX llmwiki_value_project IF NOT EXISTS FOR (v:Value) ON (v.project)",
    ];
    for s in stmts {
        run(&[(s.to_string(), json!({}))], false).await?;
    }
    Ok(())
}

/// A node label from an entity type: "sales order" → "SalesOrder".
pub fn label_for(entity_type: &str) -> String {
    let label: String = entity_type
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut cs = w.chars();
            cs.next().map(|f| f.to_ascii_uppercase().to_string() + &cs.as_str().to_ascii_lowercase()).unwrap_or_default()
        })
        .collect();
    match label.chars().next() {
        None => "Thing".into(),
        Some(c) if c.is_ascii_digit() => format!("T{label}"),
        _ if label == "Entity" || label == "Value" => format!("{label}Type"),
        _ => label.chars().take(60).collect(),
    }
}

/// A relationship type from a predicate: "works at" → "WORKS_AT".
pub fn rel_type_for(predicate: &str) -> String {
    let t: String = predicate
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_uppercase())
        .collect::<Vec<_>>()
        .join("_");
    match t.chars().next() {
        None => "RELATED_TO".into(),
        Some(c) if c.is_ascii_digit() => format!("R_{t}"),
        _ => t.chars().take(60).collect(),
    }
}

// ── Sync ────────────────────────────────────────────────────────────────

async fn pg() -> Result<crate::commands::source_index::Db, String> {
    let client = active_client().await?;
    ensure_once(&client, "neo4j", SCHEMA_SQL).await.map_err(|e| format!("neo4j schema failed: {e}"))?;
    Ok(client)
}

/// Changes when the project's shared graph does.
async fn fingerprint(client: &tokio_postgres::Client, key: &str) -> Result<String, String> {
    let row = client
        .query_one(
            "SELECT (SELECT count(*)::text || ':' || coalesce(max(id), 0)::text || ':' || coalesce(max(updated_at)::text, '') \
                     FROM llmwiki_kg_entities WHERE project_key = $1 AND cardinality(acl) = 0) || '/' || \
                    (SELECT count(*)::text || ':' || coalesce(max(id), 0)::text \
                     FROM llmwiki_kg_facts WHERE project_key = $1 AND cardinality(acl) = 0 AND invalid_at IS NULL)",
            &[&key],
        )
        .await
        .map_err(|e| format!("graph fingerprint: {e}"))?;
    Ok(row.get(0))
}

/// How a sync went.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Synced {
    pub nodes: i64,
    pub relationships: i64,
    /// A full copy (else only what changed since the last sync).
    pub full: bool,
}

fn full_every() -> Duration {
    Duration::from_secs(env("LLM_WIKI_NEO4J_FULL_HOURS").and_then(|v| v.parse::<u64>().ok()).unwrap_or(24).max(1) * 3600)
}

/// Bring one project's copy up to date. `full` copies everything and drops
/// what is gone; otherwise only what changed since the last sync is copied,
/// and counts that disagree with Postgres (rows deleted, facts revived) fall
/// back to a full copy, as does a last full copy older than a day.
pub async fn sync_project(key: &str, full: bool) -> Result<Synced, String> {
    let client = pg().await?;
    // One server at a time per project: another's run would delete this one's marks.
    let locked: bool = client
        .query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 17))", &[&key])
        .await
        .map_err(|e| format!("sync lock: {e}"))?
        .get(0);
    if !locked {
        return Err("Another server is syncing this project right now".into());
    }
    let result = sync_locked(&client, key, full).await;
    let _ = client.execute("SELECT pg_advisory_unlock(hashtextextended($1, 17))", &[&key]).await;
    if let Err(e) = &result {
        let _ = client.execute("UPDATE llmwiki_neo4j_projects SET error = $2 WHERE project_key = $1", &[&key, e]).await;
    }
    result
}

async fn sync_locked(client: &tokio_postgres::Client, key: &str, full: bool) -> Result<Synced, String> {
    // Changes from here on are the next sync's.
    let started: String = client.query_one("SELECT now()::text", &[]).await.map_err(|e| format!("clock: {e}"))?.get(0);
    let previous = client
        .query_opt(
            "SELECT watermark, COALESCE(EXTRACT(EPOCH FROM now() - full_synced_at)::float8, 1e12) FROM llmwiki_neo4j_projects WHERE project_key = $1",
            &[&key],
        )
        .await
        .map_err(|e| format!("sync state: {e}"))?;
    let (watermark, full_age) = previous.map(|r| (r.get::<_, String>(0), r.get::<_, f64>(1))).unwrap_or_default();
    let mut full = full || watermark.is_empty() || full_age >= full_every().as_secs_f64();
    let fp = fingerprint(client, key).await.unwrap_or_default();
    let (mut nodes, mut rels) = if full { copy_project(client, key, None).await? } else { copy_project(client, key, Some(&watermark)).await? };
    if !full {
        let (want_nodes, want_rels) = expected_counts(client, key).await?;
        if (want_nodes, want_rels) != (nodes, rels) {
            eprintln!("[neo4j] {key}: copy has {nodes}/{rels}, Postgres {want_nodes}/{want_rels}; copying in full");
            (nodes, rels) = copy_project(client, key, None).await?;
            full = true;
        }
    }
    client
        .execute(
            "UPDATE llmwiki_neo4j_projects SET fingerprint = $2, watermark = $3, last_synced_at = now(), \
             full_synced_at = CASE WHEN $6 THEN now() ELSE full_synced_at END, nodes = $4, relationships = $5, error = '' WHERE project_key = $1",
            &[&key, &fp, &started, &nodes, &rels, &full],
        )
        .await
        .map_err(|e| format!("record sync: {e}"))?;
    Ok(Synced { nodes, relationships: rels, full })
}

/// Nodes and relationships the copy should hold, by the copy's own rules:
/// shared entities, distinct values of shared value facts, and current
/// shared facts whose ends are both copied.
async fn expected_counts(client: &tokio_postgres::Client, key: &str) -> Result<(i64, i64), String> {
    let row = client
        .query_one(
            "WITH shared AS (SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 AND cardinality(acl) = 0), \
             facts AS (SELECT f.object_id, f.object_value FROM llmwiki_kg_facts f \
               WHERE f.project_key = $1 AND cardinality(f.acl) = 0 AND f.invalid_at IS NULL \
               AND f.subject_id IN (SELECT id FROM shared) \
               AND ((f.object_id IS NOT NULL AND f.object_id IN (SELECT id FROM shared)) \
                 OR (f.object_id IS NULL AND btrim(COALESCE(f.object_value, '')) <> ''))) \
             SELECT (SELECT count(*) FROM shared) + (SELECT count(DISTINCT object_value) FROM facts WHERE object_id IS NULL), \
                    (SELECT count(*) FROM facts)",
            &[&key],
        )
        .await
        .map_err(|e| format!("expected counts: {e}"))?;
    Ok((row.get(0), row.get(1)))
}

/// Copy the project's shared graph: everything (`since` None, and drop what
/// this copy didn't touch), or only what changed after `since`.
async fn copy_project(client: &tokio_postgres::Client, key: &str, since: Option<&str>) -> Result<(i64, i64), String> {
    let sync = uuid::Uuid::new_v4().to_string();
    // Entities, by type label.
    let mut after: i64 = 0;
    loop {
        let rows = client
            .query(
                "SELECT id, name, entity_type, description, mention_count FROM llmwiki_kg_entities \
                 WHERE project_key = $1 AND cardinality(acl) = 0 AND id > $2 \
                 AND ($4::text IS NULL OR updated_at > $4::text::timestamptz) ORDER BY id LIMIT $3",
                &[&key, &after, &BATCH, &since],
            )
            .await
            .map_err(|e| format!("read entities: {e}"))?;
        let Some(last) = rows.last() else { break };
        after = last.get(0);
        let mut by_label: std::collections::BTreeMap<String, Vec<Value>> = Default::default();
        for r in &rows {
            let t: String = r.get(2);
            by_label.entry(label_for(&t)).or_default().push(json!({
                "id": r.get::<_, i64>(0), "name": r.get::<_, String>(1), "type": t,
                "description": r.get::<_, String>(3), "mentions": r.get::<_, i32>(4),
            }));
        }
        let stmts: Vec<(String, Value)> = by_label
            .into_iter()
            .map(|(label, rows)| {
                (
                    format!(
                        "UNWIND $rows AS r MERGE (n:Entity {{pg_id: r.id}}) SET n:`{label}`, n.project = $project, n.name = r.name, \
                         n.type = r.type, n.description = r.description, n.mentions = r.mentions, n.sync = $sync"
                    ),
                    json!({ "rows": rows, "project": key, "sync": sync }),
                )
            })
            .collect();
        run(&stmts, false).await?;
    }
    // Facts: relationships between entities, or to a value.
    let mut after: i64 = 0;
    loop {
        let rows = client
            .query(
                "SELECT id, subject_id, object_id, object_value, predicate, statement, valid_from FROM llmwiki_kg_facts \
                 WHERE project_key = $1 AND cardinality(acl) = 0 AND invalid_at IS NULL AND id > $2 \
                 AND ($4::text IS NULL OR recorded_from > $4::text::timestamptz) ORDER BY id LIMIT $3",
                &[&key, &after, &BATCH, &since],
            )
            .await
            .map_err(|e| format!("read facts: {e}"))?;
        let Some(last) = rows.last() else { break };
        after = last.get(0);
        let mut groups: std::collections::BTreeMap<(String, bool), Vec<Value>> = Default::default();
        for r in &rows {
            let object: Option<i64> = r.get(2);
            let value: Option<String> = r.get(3);
            if object.is_none() && value.as_deref().is_none_or(|v| v.trim().is_empty()) {
                continue;
            }
            let predicate: String = r.get(4);
            groups.entry((rel_type_for(&predicate), object.is_some())).or_default().push(json!({
                "id": r.get::<_, i64>(0), "s": r.get::<_, i64>(1), "o": object, "v": value,
                "predicate": predicate, "statement": r.get::<_, String>(5), "since": r.get::<_, Option<String>>(6),
            }));
        }
        let set = "SET x.predicate = r.predicate, x.statement = r.statement, x.since = r.since, x.project = $project, x.sync = $sync";
        let stmts: Vec<(String, Value)> = groups
            .into_iter()
            .map(|((ty, to_entity), rows)| {
                let cypher = if to_entity {
                    format!("UNWIND $rows AS r MATCH (s:Entity {{pg_id: r.s}}) MATCH (o:Entity {{pg_id: r.o}}) MERGE (s)-[x:`{ty}` {{pg_id: r.id}}]->(o) {set}")
                } else {
                    format!(
                        "UNWIND $rows AS r MATCH (s:Entity {{pg_id: r.s}}) MERGE (v:Value {{key: $project + '|' + r.v}}) \
                         SET v.text = r.v, v.project = $project, v.sync = $sync MERGE (s)-[x:`{ty}` {{pg_id: r.id}}]->(v) {set}"
                    )
                };
                (cypher, json!({ "rows": rows, "project": key, "sync": sync }))
            })
            .collect();
        run(&stmts, false).await?;
    }
    let p = json!({ "project": key, "sync": sync });
    match since {
        // What a full copy didn't touch is gone from the project.
        None => {
            run(
                &[
                    ("MATCH (:Entity {project: $project})-[x]->() WHERE x.sync <> $sync DELETE x".into(), p.clone()),
                    ("MATCH (n:Entity {project: $project}) WHERE n.sync <> $sync DETACH DELETE n".into(), p.clone()),
                    ("MATCH (v:Value {project: $project}) WHERE v.sync <> $sync DETACH DELETE v".into(), p.clone()),
                ],
                false,
            )
            .await?;
        }
        // Facts retired since: their relationships go, and values nothing points at.
        Some(since) => {
            let retired: Vec<i64> = client
                .query(
                    "SELECT id FROM llmwiki_kg_facts WHERE project_key = $1 AND invalid_at > $2::text::timestamptz",
                    &[&key, &since],
                )
                .await
                .map_err(|e| format!("read retired facts: {e}"))?
                .iter()
                .map(|r| r.get(0))
                .collect();
            for chunk in retired.chunks(BATCH as usize) {
                run(&[("MATCH (:Entity {project: $project})-[x]->() WHERE x.pg_id IN $ids DELETE x".into(), json!({ "project": key, "ids": chunk }))], false).await?;
            }
            run(&[("MATCH (v:Value {project: $project}) WHERE NOT (v)--() DELETE v".into(), p.clone())], false).await?;
        }
    }
    let counts = run(
        &[
            ("MATCH (n {project: $project}) WHERE n:Entity OR n:Value RETURN count(n)".into(), json!({ "project": key })),
            ("MATCH (:Entity {project: $project})-[x]->() RETURN count(x)".into(), json!({ "project": key })),
        ],
        true,
    )
    .await?;
    let first = |i: usize| counts.get(i).and_then(|r| r.pointer("/data/0/row/0")).and_then(Value::as_i64).unwrap_or(0);
    Ok((first(0), first(1)))
}

/// Remove a project's copy from Neo4j.
async fn drop_project(key: &str) -> Result<(), String> {
    run(&[("MATCH (n {project: $project}) WHERE n:Entity OR n:Value DETACH DELETE n".into(), json!({ "project": key }))], false).await.map(|_| ())
}

fn sync_loop() {
    let every = env("LLM_WIKI_NEO4J_SYNC_SECONDS").and_then(|v| v.parse::<u64>().ok()).unwrap_or(300).max(30);
    loop {
        if super::http::shutting_down() {
            return;
        }
        if let Err(e) = super::block_on(sync_due()) {
            eprintln!("[neo4j] sync: {e}");
        }
        std::thread::sleep(Duration::from_secs(every));
    }
}

/// Sync every opted-in project whose graph changed since its last sync.
async fn sync_due() -> Result<(), String> {
    let client = pg().await?;
    let rows = client
        .query("SELECT project_key, fingerprint FROM llmwiki_neo4j_projects WHERE enabled", &[])
        .await
        .map_err(|e| format!("synced projects: {e}"))?;
    for r in rows {
        let (key, old): (String, String) = (r.get(0), r.get(1));
        if fingerprint(&client, &key).await? == old {
            continue;
        }
        match sync_project(&key, false).await {
            Ok(r) => eprintln!("[neo4j] synced {key} ({}): {} nodes, {} relationships", if r.full { "full" } else { "changes" }, r.nodes, r.relationships),
            Err(e) => eprintln!("[neo4j] sync of {key} failed: {e}"),
        }
    }
    Ok(())
}

// ── Commands (server/bridge.rs) ─────────────────────────────────────────

/// Neo4j's state and this project's sync.
pub async fn status(project_path: &str, can_query: bool) -> Result<Value, String> {
    let s = status_cell().lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut project = json!({ "enabled": false });
    if s.state != "off" {
        let client = pg().await?;
        if let Some(r) = client
            .query_opt(
                "SELECT enabled, to_char(last_synced_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), nodes, relationships, error \
                 FROM llmwiki_neo4j_projects WHERE project_key = $1",
                &[&project_key(project_path)],
            )
            .await
            .map_err(|e| format!("sync state: {e}"))?
        {
            project = json!({
                "enabled": r.get::<_, bool>(0), "lastSyncedAt": r.get::<_, Option<String>>(1),
                "nodes": r.get::<_, i64>(2), "relationships": r.get::<_, i64>(3), "error": r.get::<_, String>(4),
            });
        }
    }
    Ok(json!({
        "mode": s.mode, "state": if s.state.is_empty() { "off" } else { s.state.as_str() }, "message": s.message,
        "browser": if can_query { s.browser } else { None }, "canQuery": can_query, "project": project,
    }))
}

/// Opt a project in (and copy it now) or out (and remove its copy).
pub async fn set_enabled(project_path: &str, org_id: &str, user: &str, enabled: bool) -> Result<Value, String> {
    let key = project_key(project_path);
    pg().await?
        .execute(
            "INSERT INTO llmwiki_neo4j_projects (project_key, org_id, enabled, updated_by) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (project_key) DO UPDATE SET enabled = EXCLUDED.enabled, org_id = EXCLUDED.org_id, updated_by = EXCLUDED.updated_by, \
             updated_at = now(), fingerprint = CASE WHEN EXCLUDED.enabled THEN llmwiki_neo4j_projects.fingerprint ELSE '' END",
            &[&key, &org_id, &enabled, &user],
        )
        .await
        .map_err(|e| format!("save sync setting: {e}"))?;
    if !ready() {
        return Ok(json!({ "enabled": enabled, "synced": false }));
    }
    if enabled {
        let r = sync_project(&key, true).await?;
        Ok(json!({ "enabled": true, "synced": true, "nodes": r.nodes, "relationships": r.relationships }))
    } else {
        drop_project(&key).await?;
        Ok(json!({ "enabled": false }))
    }
}

/// Copy a project now (it must be opted in).
pub async fn sync_now(project_path: &str) -> Result<Value, String> {
    let key = project_key(project_path);
    let enabled = pg()
        .await?
        .query_opt("SELECT enabled FROM llmwiki_neo4j_projects WHERE project_key = $1", &[&key])
        .await
        .map_err(|e| format!("sync setting: {e}"))?
        .is_some_and(|r| r.get::<_, bool>(0));
    if !enabled {
        return Err("Turn on Neo4j sync for this project first".into());
    }
    if !ready() {
        return Err(conn().err().unwrap_or_else(|| "Neo4j is not ready yet".into()));
    }
    let r = sync_project(&key, true).await?;
    Ok(json!({ "nodes": r.nodes, "relationships": r.relationships, "full": r.full }))
}

/// Whether this installation may offer the Cypher console: one organization.
pub async fn single_org() -> Result<bool, String> {
    let n: i64 = active_client().await?.query_one("SELECT count(*) FROM llmwiki_orgs", &[]).await.map_err(|e| format!("orgs: {e}"))?.get(0);
    Ok(n <= 1)
}

/// Run a read-only Cypher query. `$project` is the current project's key.
/// Rows (at most `MAX_ROWS`) and the nodes and relationships they contain.
pub async fn query(project_path: &str, cypher: &str, params: Option<&Map<String, Value>>) -> Result<Value, String> {
    if !ready() {
        return Err(conn().err().unwrap_or_else(|| "Neo4j is not ready yet".into()));
    }
    let cypher = cypher.trim();
    if cypher.is_empty() {
        return Err("Write a Cypher query".into());
    }
    let mut p = params.cloned().unwrap_or_default();
    p.insert("project".into(), json!(project_key(project_path)));
    let started = std::time::Instant::now();
    let results = run_with(&[(cypher.to_string(), Value::Object(p))], true, &["row", "graph"]).await?;
    let result = results.into_iter().next().unwrap_or(json!({}));
    let columns = result.get("columns").cloned().unwrap_or(json!([]));
    let data = result.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
    let truncated = data.len() > MAX_ROWS;
    let mut nodes: Map<String, Value> = Map::new();
    let mut rels: Map<String, Value> = Map::new();
    let mut rows = Vec::new();
    for d in data.into_iter().take(MAX_ROWS) {
        rows.push(d.get("row").cloned().unwrap_or(json!([])));
        if let Some(g) = d.get("graph") {
            for n in g.get("nodes").and_then(Value::as_array).into_iter().flatten() {
                if let Some(id) = n.get("id").and_then(Value::as_str) {
                    nodes.insert(id.to_string(), n.clone());
                }
            }
            for r in g.get("relationships").and_then(Value::as_array).into_iter().flatten() {
                if let Some(id) = r.get("id").and_then(Value::as_str) {
                    rels.insert(id.to_string(), r.clone());
                }
            }
        }
    }
    Ok(json!({
        "columns": columns, "rows": rows, "truncated": truncated, "ms": started.elapsed().as_millis() as u64,
        "graph": { "nodes": nodes.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "relationships": rels.into_iter().map(|(_, v)| v).collect::<Vec<_>>() },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_and_relationship_types() {
        assert_eq!(label_for("sales order"), "SalesOrder");
        assert_eq!(label_for("person"), "Person");
        assert_eq!(label_for("Inventory_Snapshot"), "InventorySnapshot");
        assert_eq!(label_for(""), "Thing");
        assert_eq!(label_for("2fa"), "T2fa");
        assert_eq!(label_for("entity"), "EntityType");
        assert_eq!(label_for("`x`) DETACH DELETE n //"), "XDetachDeleteN", "nothing but letters and digits reaches Cypher");
        assert_eq!(rel_type_for("works at"), "WORKS_AT");
        assert_eq!(rel_type_for("has_customer"), "HAS_CUSTOMER");
        assert_eq!(rel_type_for(""), "RELATED_TO");
        assert_eq!(rel_type_for("3rd party"), "R_3RD_PARTY");
        assert_eq!(rel_type_for("a`]->(b) DELETE b"), "A_B_DELETE_B");
    }
}
