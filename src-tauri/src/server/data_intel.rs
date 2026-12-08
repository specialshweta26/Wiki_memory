//! Data intelligence (plans/data-intelligence.md): database schemas →
//! business meaning → a governed ontology → the knowledge graph, plus
//! "what data should I look at?" for a business question, and lineage.
//!
//! - Schemas come from a connector's `discover` probe (any kind that answers
//!   it) and are kept as snapshots, so changes between scans are listed.
//! - Business meaning is proposed by the model and marked `inferred`, with a
//!   confidence; a person can mark it `verified` or edit it (`edited`). A new
//!   interpretation never overwrites what a person verified or edited.
//! - The ontology is versioned: drafts, one approved version, history and
//!   rollback. Approving writes `ontology.json` (extraction) and maps tables
//!   to business entity types on their connectors (records sync).
//! - Recommendations are grounded: tables and columns the catalog does not
//!   have are dropped, and investigation steps are hypotheses, not causes.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::connectors;
use crate::commands::source_index::{ensure_once, project_key, Db};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_di_tables (
    project_key  text        NOT NULL,
    connector_id text        NOT NULL,
    connector    text        NOT NULL,
    table_name   text        NOT NULL,
    info         jsonb       NOT NULL,
    hash         text        NOT NULL,
    scanned_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, connector_id, table_name)
);
CREATE TABLE IF NOT EXISTS llmwiki_di_changes (
    id           bigserial   PRIMARY KEY,
    project_key  text        NOT NULL,
    connector    text        NOT NULL,
    table_name   text        NOT NULL,
    change       text        NOT NULL,
    detail       text        NOT NULL DEFAULT '',
    detected_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_di_changes_project ON llmwiki_di_changes (project_key, detected_at DESC);
CREATE TABLE IF NOT EXISTS llmwiki_di_semantics (
    project_key  text        NOT NULL,
    connector    text        NOT NULL,
    table_name   text        NOT NULL,
    column_name  text        NOT NULL DEFAULT '',
    info         jsonb       NOT NULL,
    confidence   real        NOT NULL DEFAULT 0.5,
    status       text        NOT NULL DEFAULT 'inferred',
    updated_by   text        NOT NULL DEFAULT '',
    updated_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, connector, table_name, column_name)
);
CREATE TABLE IF NOT EXISTS llmwiki_di_kpis (
    project_key  text        NOT NULL,
    name         text        NOT NULL,
    info         jsonb       NOT NULL,
    status       text        NOT NULL DEFAULT 'inferred',
    updated_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, name)
);
CREATE TABLE IF NOT EXISTS llmwiki_di_ontology (
    id           bigserial   PRIMARY KEY,
    project_key  text        NOT NULL,
    version      integer     NOT NULL,
    status       text        NOT NULL DEFAULT 'draft',
    model        jsonb       NOT NULL,
    note         text        NOT NULL DEFAULT '',
    author       text        NOT NULL DEFAULT '',
    created_at   timestamptz NOT NULL DEFAULT now(),
    approved_by  text,
    approved_at  timestamptz,
    UNIQUE (project_key, version)
);
"#;

async fn client() -> Result<Db, String> {
    let client = crate::commands::tenancy::schema_ready().await?;
    ensure_once(&client, "data_intel", SCHEMA_SQL).await.map_err(|e| format!("data intelligence schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

fn sha(value: &Value) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.to_string().as_bytes());
    digest.iter().take(10).map(|b| format!("{b:02x}")).collect()
}

// ── 2. Schema discovery ─────────────────────────────────────────────────

/// A column's identity for change detection: name and type.
fn column_types(info: &Value) -> BTreeMap<String, String> {
    info.get("columns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| Some((c.get("name")?.as_str()?.to_string(), c.get("type").and_then(Value::as_str).unwrap_or("").to_string())))
        .collect()
}

/// What changed between two scans of a table, as (change, detail) pairs.
pub fn diff_table(before: &Value, after: &Value) -> Vec<(String, String)> {
    let (a, b) = (column_types(before), column_types(after));
    let mut out = Vec::new();
    for (name, ty) in &b {
        match a.get(name) {
            None => out.push(("column_added".to_string(), format!("{name} ({ty})"))),
            Some(old) if old != ty => out.push(("type_changed".to_string(), format!("{name}: {old} → {ty}"))),
            _ => {}
        }
    }
    for name in a.keys().filter(|n| !b.contains_key(*n)) {
        out.push(("column_removed".to_string(), name.clone()));
    }
    let fks = |v: &Value| -> BTreeSet<String> {
        v.get("foreignKeys").and_then(Value::as_array).into_iter().flatten().map(|f| f.to_string()).collect()
    };
    if fks(before) != fks(after) {
        out.push(("keys_changed".to_string(), "foreign keys changed".to_string()));
    }
    out
}

/// Scan a connector's schema through its runner and keep the snapshot.
/// Returns the tables and the changes since the last scan.
pub async fn scan(project_path: &str, owner: &str, connector_id: &str) -> Result<Value, String> {
    let connector = connectors::get(connector_id).await?.filter(|c| c.project_path == project_path).ok_or_else(|| format!("Unknown connector: {connector_id}"))?;
    let probe = connectors::ProbeInput {
        kind: connector.kind.clone(),
        action: "discover".into(),
        config: connector.config.clone(),
        secrets: BTreeMap::new(),
        connector_id: Some(connector.id.clone()),
    };
    let id = connectors::probe_create(project_path, owner, &probe).await?;
    let answer = loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let state = connectors::probe_result(&id, project_path).await?.ok_or("probe vanished")?;
        if !matches!(state.get("status").and_then(Value::as_str), Some("pending" | "running")) {
            break state;
        }
    };
    if answer.get("status").and_then(Value::as_str) != Some("ok") {
        return Err(answer.get("error").and_then(Value::as_str).unwrap_or("the connector runner could not read the schema").to_string());
    }
    let tables: Vec<Value> = answer.pointer("/result/tables").and_then(Value::as_array).cloned().unwrap_or_default();
    if tables.is_empty() {
        return Err(format!("{} has no tables to describe (its kind lists none)", connector.name));
    }
    store_scan(project_path, &connector.id, &connector.connector, &tables).await
}

/// Keep a scan's tables, record what changed, forget tables that are gone.
pub async fn store_scan(project_path: &str, connector_id: &str, connector: &str, tables: &[Value]) -> Result<Value, String> {
    let key = project_key(project_path);
    let client = client().await?;
    let previous: BTreeMap<String, (Value, String)> = client
        .query("SELECT table_name, info::text, hash FROM llmwiki_di_tables WHERE project_key = $1 AND connector_id = $2", &[&key, &connector_id])
        .await
        .map_err(|e| db("read schema", e))?
        .iter()
        .map(|r| (r.get::<_, String>(0), (serde_json::from_str(r.get::<_, &str>(1)).unwrap_or(Value::Null), r.get::<_, String>(2))))
        .collect();
    let first_scan = previous.is_empty();
    let mut changes: Vec<Value> = Vec::new();
    let mut seen = BTreeSet::new();
    for table in tables {
        let Some(name) = table.get("name").and_then(Value::as_str) else { continue };
        seen.insert(name.to_string());
        // Row counts move every day; they are not a schema change.
        let mut shape = table.clone();
        if let Some(obj) = shape.as_object_mut() {
            obj.remove("rows");
            obj.remove("suggest");
            obj.remove("samples");
        }
        let hash = sha(&shape);
        let mut found: Vec<(String, String)> = Vec::new();
        match previous.get(name) {
            None if !first_scan => found.push(("table_added".into(), String::new())),
            Some((old, old_hash)) if *old_hash != hash => found = diff_table(old, table),
            _ => {}
        }
        for (change, detail) in found {
            client
                .execute(
                    "INSERT INTO llmwiki_di_changes (project_key, connector, table_name, change, detail) VALUES ($1,$2,$3,$4,$5)",
                    &[&key, &connector, &name, &change, &detail],
                )
                .await
                .map_err(|e| db("record schema change", e))?;
            changes.push(json!({ "connector": connector, "table": name, "change": change, "detail": detail }));
        }
        client
            .execute(
                "INSERT INTO llmwiki_di_tables (project_key, connector_id, connector, table_name, info, hash, scanned_at) VALUES ($1,$2,$3,$4,$5::text::jsonb,$6, now()) \
                 ON CONFLICT (project_key, connector_id, table_name) DO UPDATE SET connector = EXCLUDED.connector, info = EXCLUDED.info, hash = EXCLUDED.hash, scanned_at = now()",
                &[&key, &connector_id, &connector, &name, &table.to_string(), &hash],
            )
            .await
            .map_err(|e| db("store schema", e))?;
    }
    for gone in previous.keys().filter(|n| !seen.contains(*n)) {
        client
            .execute("INSERT INTO llmwiki_di_changes (project_key, connector, table_name, change) VALUES ($1,$2,$3,'table_removed')", &[&key, &connector, gone])
            .await
            .map_err(|e| db("record schema change", e))?;
        client
            .execute("DELETE FROM llmwiki_di_tables WHERE project_key = $1 AND connector_id = $2 AND table_name = $3", &[&key, &connector_id, gone])
            .await
            .map_err(|e| db("forget table", e))?;
        changes.push(json!({ "connector": connector, "table": gone, "change": "table_removed" }));
    }
    Ok(json!({ "tables": seen.len(), "changes": changes, "firstScan": first_scan }))
}

/// A scanned table with its business meaning.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CatalogTable {
    pub connector_id: String,
    pub connector: String,
    pub table: String,
    pub info: Value,
    pub scanned_at: String,
    /// Business meaning of the table (`column` empty) and of its columns.
    pub semantics: Option<Value>,
    pub columns: BTreeMap<String, Value>,
}

/// Every scanned table of the project with its semantics.
pub async fn catalog(project_path: &str) -> Result<Vec<CatalogTable>, String> {
    let key = project_key(project_path);
    let client = client().await?;
    let rows = client
        .query(
            "SELECT connector_id, connector, table_name, info::text, to_char(scanned_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_di_tables WHERE project_key = $1 ORDER BY connector, table_name",
            &[&key],
        )
        .await
        .map_err(|e| db("read catalog", e))?;
    let mut tables: Vec<CatalogTable> = rows
        .iter()
        .map(|r| CatalogTable {
            connector_id: r.get(0),
            connector: r.get(1),
            table: r.get(2),
            info: serde_json::from_str(r.get::<_, &str>(3)).unwrap_or(Value::Null),
            scanned_at: r.get(4),
            ..Default::default()
        })
        .collect();
    let semantics = client
        .query(
            "SELECT connector, table_name, column_name, info::text, confidence, status, updated_by FROM llmwiki_di_semantics WHERE project_key = $1",
            &[&key],
        )
        .await
        .map_err(|e| db("read semantics", e))?;
    for r in &semantics {
        let (connector, table, column): (String, String, String) = (r.get(0), r.get(1), r.get(2));
        let mut info: Value = serde_json::from_str(r.get::<_, &str>(3)).unwrap_or(json!({}));
        if let Some(obj) = info.as_object_mut() {
            obj.insert("confidence".into(), json!(r.get::<_, f32>(4)));
            obj.insert("status".into(), json!(r.get::<_, String>(5)));
            obj.insert("updatedBy".into(), json!(r.get::<_, String>(6)));
        }
        if let Some(t) = tables.iter_mut().find(|t| t.connector == connector && t.table == table) {
            if column.is_empty() {
                t.semantics = Some(info);
            } else {
                t.columns.insert(column, info);
            }
        }
    }
    // Keys a person accepted from the guesses count as foreign keys.
    super::data_keys::merge_accepted(&key, &mut tables).await?;
    Ok(tables)
}

/// Recent schema changes.
pub async fn changes(project_path: &str, limit: i64) -> Result<Vec<Value>, String> {
    let rows = client()
        .await?
        .query(
            "SELECT connector, table_name, change, detail, to_char(detected_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_di_changes WHERE project_key = $1 ORDER BY detected_at DESC, id DESC LIMIT $2",
            &[&project_key(project_path), &limit],
        )
        .await
        .map_err(|e| db("read changes", e))?;
    Ok(rows
        .iter()
        .map(|r| json!({ "connector": r.get::<_, String>(0), "table": r.get::<_, String>(1), "change": r.get::<_, String>(2), "detail": r.get::<_, String>(3), "at": r.get::<_, String>(4) }))
        .collect())
}

// ── 3. Business semantics ──────────────────────────────────────────────

pub const TABLE_ROLES: &[&str] = &["fact", "dimension", "master", "event", "link", "reference", "log", "other"];
pub const COLUMN_KINDS: &[&str] = &["identifier", "foreign_key", "dimension", "measure", "date", "attribute", "text", "pii", "other"];

const INTERPRET_SYSTEM: &str = "You are a senior data analyst who explains databases in business language. \
For each table you are given (name, columns with types, keys, foreign keys, row count, example values), say what it \
means to the business. Expand cryptic names (ord_hdr → Sales Order Header, cust_id → Customer Identifier). \
Answer with JSON only: {\"tables\": [{\"table\": \"<connector/table exactly as given>\", \"businessName\": \"...\", \
\"description\": \"one or two sentences\", \"concept\": \"the business entity or event a row is, singular (Customer, Sales Order, Stock Movement)\", \
\"role\": \"fact|dimension|master|event|link|reference|log|other\", \"confidence\": 0.0-1.0, \
\"columns\": [{\"column\": \"<name exactly as given>\", \"businessName\": \"...\", \"meaning\": \"short\", \
\"kind\": \"identifier|foreign_key|dimension|measure|date|attribute|text|pii|other\", \"confidence\": 0.0-1.0}]}], \
\"kpis\": [{\"name\": \"Net Sales\", \"description\": \"...\", \"formula\": \"SUM(order_items.amount) - SUM(returns.amount)\", \"tables\": [\"connector/table\"]}]}. \
Measures are numbers you add up or average (amounts, quantities); dimensions are what you group by (status, region, category). \
Mark personal data (names of people, emails, phone numbers, addresses) as pii. Lower the confidence when names are ambiguous. \
Do not invent tables or columns.";

fn table_brief(t: &CatalogTable) -> Value {
    let samples = t.info.get("samples").cloned().unwrap_or(Value::Null);
    json!({
        "table": format!("{}/{}", t.connector, t.table),
        "rows": t.info.get("rows"),
        "primaryKey": t.info.get("primaryKey"),
        "foreignKeys": t.info.get("foreignKeys"),
        "columns": t.info.get("columns").and_then(Value::as_array).map(|cols| cols.iter().map(|c| {
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            json!({ "name": name, "type": c.get("type"), "examples": samples.get(name) })
        }).collect::<Vec<_>>()),
    })
}

/// Pull the first JSON object out of a model answer.
pub fn json_object(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    serde_json::from_str(text.get(start..=end)?).ok()
}

fn clamp_confidence(v: Option<&Value>) -> f32 {
    v.and_then(Value::as_f64).map(|c| c.clamp(0.0, 1.0) as f32).unwrap_or(0.5)
}

/// Ask the model what the scanned tables mean; keeps what a person verified
/// or edited. `only` limits it to some tables ("connector/table").
pub async fn interpret(project_path: &str, llm: &crate::agent::provider::LlmConfig, only: &[String]) -> Result<Value, String> {
    let tables: Vec<CatalogTable> = catalog(project_path).await?.into_iter().filter(|t| only.is_empty() || only.contains(&format!("{}/{}", t.connector, t.table))).collect();
    if tables.is_empty() {
        return Err("Scan a connector's schema first".into());
    }
    let key = project_key(project_path);
    let llm_client = crate::agent::provider::LlmClient::new(llm.clone())?.structured_task_config(INTERPRET_MAX_TOKENS);
    let (mut described, mut columns, mut kpis) = (0usize, 0usize, 0usize);
    let mut failed: Vec<String> = Vec::new();
    // Batches sized by columns: the answer describes every column, and a
    // reply cut off at the token limit is not JSON. A batch whose answer
    // still isn't JSON is split in half and asked again, down to one table.
    let mut queue: std::collections::VecDeque<Vec<CatalogTable>> = interpret_batches(&tables).into_iter().map(|b| b.into_iter().cloned().collect()).collect();
    while let Some(batch) = queue.pop_front() {
        let prompt = json!({ "tables": batch.iter().map(table_brief).collect::<Vec<_>>() }).to_string();
        let raw = match llm_client.generate_text(INTERPRET_SYSTEM, &prompt, &[]).await {
            Ok(raw) => raw,
            Err(err) if batch.len() > 1 => {
                eprintln!("[data] interpretation of {} tables failed ({err}); splitting", batch.len());
                let (a, b) = batch.split_at(batch.len() / 2);
                queue.push_front(b.to_vec());
                queue.push_front(a.to_vec());
                continue;
            }
            Err(err) => {
                eprintln!("[data] interpretation of {} failed: {err}", batch[0].table);
                failed.push(format!("{}/{}", batch[0].connector, batch[0].table));
                continue;
            }
        };
        let Some(answer) = json_object(&raw) else {
            if batch.len() > 1 {
                eprintln!("[data] interpretation of {} tables was not JSON (cut off?); splitting", batch.len());
                let (a, b) = batch.split_at(batch.len() / 2);
                queue.push_front(b.to_vec());
                queue.push_front(a.to_vec());
            } else {
                eprintln!("[data] no JSON in interpretation of {}: {}", batch[0].table, raw.chars().take(200).collect::<String>());
                failed.push(format!("{}/{}", batch[0].connector, batch[0].table));
            }
            continue;
        };
        let (d, c, k) = store_interpretation(&key, &batch, &answer).await?;
        described += d;
        columns += c;
        kpis += k;
    }
    Ok(json!({ "tables": described, "columns": columns, "kpis": kpis, "failed": failed }))
}

/// Room for the model's answer; a table's description is about 60 tokens a column.
const INTERPRET_MAX_TOKENS: u32 = 16_000;
/// Columns per model call, and tables per call at most.
const INTERPRET_COLUMNS_PER_CALL: usize = 60;
const INTERPRET_TABLES_PER_CALL: usize = 6;

/// Tables in order, grouped so each call describes at most
/// `INTERPRET_COLUMNS_PER_CALL` columns (a wider table goes alone).
fn interpret_batches(tables: &[CatalogTable]) -> Vec<Vec<&CatalogTable>> {
    let width = |t: &CatalogTable| t.info.get("columns").and_then(Value::as_array).map_or(1, |c| c.len().max(1));
    let mut out: Vec<Vec<&CatalogTable>> = Vec::new();
    let mut used = 0;
    for t in tables {
        let w = width(t);
        let full = out.last().is_none_or(|b| b.len() >= INTERPRET_TABLES_PER_CALL || used + w > INTERPRET_COLUMNS_PER_CALL);
        if full {
            out.push(Vec::new());
            used = 0;
        }
        out.last_mut().expect("a batch").push(t);
        used += w;
    }
    out
}

/// Keep a model interpretation for these tables (grounded: unknown names dropped).
pub async fn store_interpretation(key: &str, batch: &[CatalogTable], answer: &Value) -> Result<(usize, usize, usize), String> {
    let client = client().await?;
    let (mut described, mut columns, mut kpis) = (0usize, 0usize, 0usize);
    for t in answer.get("tables").and_then(Value::as_array).into_iter().flatten() {
        let name = t.get("table").and_then(Value::as_str).unwrap_or("");
        let Some(table) = batch.iter().find(|b| format!("{}/{}", b.connector, b.table) == name || b.table == name) else { continue };
        let role = t.get("role").and_then(Value::as_str).filter(|r| TABLE_ROLES.contains(r)).unwrap_or("other");
        let info = json!({
            "businessName": t.get("businessName").and_then(Value::as_str).unwrap_or(&table.table),
            "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
            "concept": t.get("concept").and_then(Value::as_str).unwrap_or(""),
            "role": role,
        });
        upsert_inferred(&client, key, &table.connector, &table.table, "", &info, clamp_confidence(t.get("confidence"))).await?;
        described += 1;
        let known = column_types(&table.info);
        for c in t.get("columns").and_then(Value::as_array).into_iter().flatten() {
            let Some(col) = c.get("column").and_then(Value::as_str).filter(|c| known.contains_key(*c)) else { continue };
            let kind = c.get("kind").and_then(Value::as_str).filter(|k| COLUMN_KINDS.contains(k)).unwrap_or("other");
            let info = json!({
                "businessName": c.get("businessName").and_then(Value::as_str).unwrap_or(col),
                "meaning": c.get("meaning").and_then(Value::as_str).unwrap_or(""),
                "kind": kind,
            });
            upsert_inferred(&client, key, &table.connector, &table.table, col, &info, clamp_confidence(c.get("confidence"))).await?;
            columns += 1;
        }
    }
    let known_tables: BTreeSet<String> = batch.iter().map(|b| format!("{}/{}", b.connector, b.table)).collect();
    for k in answer.get("kpis").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = k.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) else { continue };
        let tables: Vec<&str> = k.get("tables").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|t| known_tables.contains(*t)).collect();
        if tables.is_empty() {
            continue;
        }
        let info = json!({ "description": k.get("description").and_then(Value::as_str).unwrap_or(""), "formula": k.get("formula").and_then(Value::as_str).unwrap_or(""), "tables": tables });
        client
            .execute(
                "INSERT INTO llmwiki_di_kpis (project_key, name, info) VALUES ($1,$2,$3::text::jsonb) \
                 ON CONFLICT (project_key, name) DO UPDATE SET info = EXCLUDED.info, updated_at = now() WHERE llmwiki_di_kpis.status = 'inferred'",
                &[&key, &name, &info.to_string()],
            )
            .await
            .map_err(|e| db("store KPI", e))?;
        kpis += 1;
    }
    Ok((described, columns, kpis))
}

async fn upsert_inferred(client: &Db, key: &str, connector: &str, table: &str, column: &str, info: &Value, confidence: f32) -> Result<(), String> {
    client
        .execute(
            "INSERT INTO llmwiki_di_semantics (project_key, connector, table_name, column_name, info, confidence, status, updated_by) \
             VALUES ($1,$2,$3,$4,$5::text::jsonb,$6,'inferred','model') \
             ON CONFLICT (project_key, connector, table_name, column_name) DO UPDATE SET info = EXCLUDED.info, confidence = EXCLUDED.confidence, updated_at = now(), updated_by = 'model' \
             WHERE llmwiki_di_semantics.status = 'inferred'",
            &[&key, &connector, &table, &column, &info.to_string(), &confidence],
        )
        .await
        .map_err(|e| db("store semantics", e))?;
    Ok(())
}

/// A person verifies (`info` null) or edits a table's or column's meaning.
pub async fn update_semantics(project_path: &str, user: &str, connector: &str, table: &str, column: &str, info: Option<&Value>) -> Result<(), String> {
    let key = project_key(project_path);
    let client = client().await?;
    let n = match info {
        None => client
            .execute(
                "UPDATE llmwiki_di_semantics SET status = 'verified', confidence = 1, updated_by = $5, updated_at = now() \
                 WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND column_name = $4",
                &[&key, &connector, &table, &column, &user],
            )
            .await
            .map_err(|e| db("verify semantics", e))?,
        Some(info) => {
            if !info.is_object() {
                return Err("info must be an object".into());
            }
            client
                .execute(
                    "INSERT INTO llmwiki_di_semantics (project_key, connector, table_name, column_name, info, confidence, status, updated_by) \
                     VALUES ($1,$2,$3,$4,$5::text::jsonb,1,'edited',$6) \
                     ON CONFLICT (project_key, connector, table_name, column_name) DO UPDATE SET info = EXCLUDED.info, confidence = 1, status = 'edited', updated_by = EXCLUDED.updated_by, updated_at = now()",
                    &[&key, &connector, &table, &column, &info.to_string(), &user],
                )
                .await
                .map_err(|e| db("edit semantics", e))?
        }
    };
    if n == 0 {
        return Err("Unknown table or column".into());
    }
    Ok(())
}

pub async fn kpis(project_path: &str) -> Result<Vec<Value>, String> {
    let rows = client()
        .await?
        .query("SELECT name, info::text, status FROM llmwiki_di_kpis WHERE project_key = $1 ORDER BY name", &[&project_key(project_path)])
        .await
        .map_err(|e| db("read KPIs", e))?;
    Ok(rows
        .iter()
        .map(|r| {
            let mut info: Value = serde_json::from_str(r.get::<_, &str>(1)).unwrap_or(json!({}));
            if let Some(obj) = info.as_object_mut() {
                obj.insert("name".into(), json!(r.get::<_, String>(0)));
                obj.insert("status".into(), json!(r.get::<_, String>(2)));
            }
            info
        })
        .collect())
}

// ── 4. Ontology ─────────────────────────────────────────────────────────

/// The business ontology: what the studio edits and versions.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct BusinessOntology {
    pub entities: Vec<OntEntity>,
    pub relations: Vec<OntRelation>,
    pub metrics: Vec<OntMetric>,
    pub rules: Vec<OntRule>,
    pub instructions: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OntEntity {
    pub name: String,
    pub description: String,
    pub synonyms: Vec<String>,
    /// For hierarchies: the broader entity (Customer → Party).
    pub parent: String,
    /// Tables whose rows are this entity: "connector/table".
    pub tables: Vec<String>,
    pub attributes: Vec<OntAttribute>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OntAttribute {
    pub name: String,
    pub description: String,
    /// "connector/table.column"
    pub column: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OntRelation {
    pub name: String,
    pub from: String,
    pub to: String,
    /// one-to-one | one-to-many | many-to-one | many-to-many
    pub cardinality: String,
    pub description: String,
    /// The foreign key behind it: "connector/table.column".
    pub via: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OntMetric {
    pub name: String,
    pub description: String,
    pub formula: String,
    /// "connector/table.column"
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OntRule {
    pub name: String,
    pub description: String,
}

const CARDINALITIES: &[&str] = &["one-to-one", "one-to-many", "many-to-one", "many-to-many"];

/// Problems that block approval (empty = fine).
pub fn validate_ontology(model: &BusinessOntology) -> Vec<String> {
    let mut problems = Vec::new();
    let mut names = BTreeSet::new();
    for e in &model.entities {
        let n = e.name.trim();
        if n.is_empty() {
            problems.push("an entity has no name".to_string());
        } else if !names.insert(n.to_lowercase()) {
            problems.push(format!("entity {n} is defined twice"));
        }
    }
    for e in &model.entities {
        if !e.parent.trim().is_empty() && !names.contains(&e.parent.trim().to_lowercase()) {
            problems.push(format!("{}: parent {} is not an entity", e.name, e.parent));
        }
        if !e.parent.trim().is_empty() && e.parent.trim().eq_ignore_ascii_case(e.name.trim()) {
            problems.push(format!("{} cannot be its own parent", e.name));
        }
    }
    // A table maps to one entity.
    let mut owners: BTreeMap<String, String> = BTreeMap::new();
    for e in &model.entities {
        for t in &e.tables {
            if let Some(other) = owners.insert(t.clone(), e.name.clone()) {
                if other != e.name {
                    problems.push(format!("table {t} is mapped to both {other} and {}", e.name));
                }
            }
        }
    }
    for r in &model.relations {
        if r.name.trim().is_empty() {
            problems.push(format!("a relation from {} to {} has no name", r.from, r.to));
        }
        for end in [&r.from, &r.to] {
            if !names.contains(&end.trim().to_lowercase()) {
                problems.push(format!("relation {}: {} is not an entity", r.name, end));
            }
        }
        if !r.cardinality.is_empty() && !CARDINALITIES.contains(&r.cardinality.as_str()) {
            problems.push(format!("relation {}: cardinality must be one of {}", r.name, CARDINALITIES.join(", ")));
        }
    }
    let mut metric_names = BTreeSet::new();
    for m in &model.metrics {
        if m.name.trim().is_empty() || !metric_names.insert(m.name.trim().to_lowercase()) {
            problems.push(format!("metric \"{}\" is unnamed or defined twice", m.name));
        }
    }
    problems
}

/// What changed between two versions, in a line or two.
pub fn summarize_diff(before: &BusinessOntology, after: &BusinessOntology) -> Vec<String> {
    fn names<T>(items: &[T], name: impl Fn(&T) -> &str) -> BTreeSet<String> {
        items.iter().map(|i| name(i).trim().to_string()).collect()
    }
    let mut out = Vec::new();
    let pairs: [(&str, BTreeSet<String>, BTreeSet<String>); 3] = [
        ("entity", names(&before.entities, |e| &e.name), names(&after.entities, |e| &e.name)),
        ("relation", names(&before.relations, |r| &r.name), names(&after.relations, |r| &r.name)),
        ("metric", names(&before.metrics, |m| &m.name), names(&after.metrics, |m| &m.name)),
    ];
    for (kind, a, b) in pairs {
        let added: Vec<&String> = b.difference(&a).collect();
        let removed: Vec<&String> = a.difference(&b).collect();
        if !added.is_empty() {
            out.push(format!("added {kind} {}", added.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if !removed.is_empty() {
            out.push(format!("removed {kind} {}", removed.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
        }
    }
    let changed: Vec<&str> = after
        .entities
        .iter()
        .filter(|e| before.entities.iter().any(|o| o.name == e.name && o != *e))
        .map(|e| e.name.as_str())
        .collect();
    if !changed.is_empty() {
        out.push(format!("changed {}", changed.join(", ")));
    }
    out
}

fn version_row(r: &tokio_postgres::Row) -> Value {
    json!({
        "version": r.get::<_, i32>(0),
        "status": r.get::<_, String>(1),
        "model": serde_json::from_str::<Value>(r.get::<_, &str>(2)).unwrap_or(json!({})),
        "note": r.get::<_, String>(3),
        "author": r.get::<_, String>(4),
        "createdAt": r.get::<_, String>(5),
        "approvedBy": r.get::<_, Option<String>>(6),
        "approvedAt": r.get::<_, Option<String>>(7),
    })
}

/// Author and approver by email (ids when the person is gone).
const VERSION_COLUMNS: &str = "version, status, model::text, note, \
    COALESCE((SELECT email FROM llmwiki_users u WHERE u.id = o.author), o.author), \
    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
    COALESCE((SELECT email FROM llmwiki_users u WHERE u.id = o.approved_by), o.approved_by), \
    to_char(approved_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

/// Every version, newest first, with the approved one and the open draft.
pub async fn ontology(project_path: &str) -> Result<Value, String> {
    let rows = client()
        .await?
        .query(
            &format!("SELECT {VERSION_COLUMNS} FROM llmwiki_di_ontology o WHERE project_key = $1 ORDER BY version DESC LIMIT 100"),
            &[&project_key(project_path)],
        )
        .await
        .map_err(|e| db("read ontology", e))?;
    let versions: Vec<Value> = rows.iter().map(version_row).collect();
    let approved = versions.iter().find(|v| v["status"] == "approved").cloned();
    let draft = versions.iter().find(|v| v["status"] == "draft").cloned();
    Ok(json!({ "approved": approved, "draft": draft, "versions": versions.iter().map(|v| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() { o.remove("model"); }
        v
    }).collect::<Vec<_>>() }))
}

async fn version_model(client: &Db, key: &str, version: i32) -> Result<BusinessOntology, String> {
    let row = client
        .query_opt("SELECT model::text FROM llmwiki_di_ontology WHERE project_key = $1 AND version = $2", &[&key, &version])
        .await
        .map_err(|e| db("read ontology version", e))?
        .ok_or_else(|| format!("Unknown ontology version: {version}"))?;
    serde_json::from_str(row.get::<_, &str>(0)).map_err(|e| e.to_string())
}

/// Save the draft (one open draft per project; saving replaces it).
pub async fn save_draft(project_path: &str, user: &str, model: &BusinessOntology, note: &str) -> Result<Value, String> {
    let key = project_key(project_path);
    let client = client().await?;
    let text = serde_json::to_string(model).map_err(|e| e.to_string())?;
    let updated = client
        .execute(
            "UPDATE llmwiki_di_ontology SET model = $2::text::jsonb, note = $3, author = $4, created_at = now() WHERE project_key = $1 AND status = 'draft'",
            &[&key, &text, &note, &user],
        )
        .await
        .map_err(|e| db("save ontology draft", e))?;
    if updated == 0 {
        client
            .execute(
                "INSERT INTO llmwiki_di_ontology (project_key, version, status, model, note, author) \
                 VALUES ($1, COALESCE((SELECT max(version) FROM llmwiki_di_ontology WHERE project_key = $1), 0) + 1, 'draft', $2::text::jsonb, $3, $4)",
                &[&key, &text, &note, &user],
            )
            .await
            .map_err(|e| db("create ontology draft", e))?;
    }
    Ok(json!({ "problems": validate_ontology(model) }))
}

pub async fn discard_draft(project_path: &str) -> Result<bool, String> {
    let n = client()
        .await?
        .execute("DELETE FROM llmwiki_di_ontology WHERE project_key = $1 AND status = 'draft'", &[&project_key(project_path)])
        .await
        .map_err(|e| db("discard draft", e))?;
    Ok(n > 0)
}

/// Approve the draft (or, for a rollback, a copy of an older version):
/// archive the previous approved one, write `ontology.json`, and map tables
/// to entity types on their connectors. Returns what changed.
pub async fn approve(project_path: &str, user: &str, rollback_to: Option<i32>) -> Result<Value, String> {
    let key = project_key(project_path);
    let client = client().await?;
    let previous = client
        .query_opt("SELECT version FROM llmwiki_di_ontology WHERE project_key = $1 AND status = 'approved'", &[&key])
        .await
        .map_err(|e| db("read approved ontology", e))?
        .map(|r| r.get::<_, i32>(0));
    let model = match rollback_to {
        Some(version) => {
            let model = version_model(&client, &key, version).await?;
            discard_draft(project_path).await?;
            save_draft(project_path, user, &model, &format!("rollback to version {version}")).await?;
            model
        }
        None => {
            let row = client
                .query_opt("SELECT version FROM llmwiki_di_ontology WHERE project_key = $1 AND status = 'draft'", &[&key])
                .await
                .map_err(|e| db("read draft", e))?
                .ok_or("There is no draft to approve")?;
            version_model(&client, &key, row.get(0)).await?
        }
    };
    let problems = validate_ontology(&model);
    if !problems.is_empty() {
        return Err(format!("Fix these first: {}", problems.join("; ")));
    }
    let before = match previous {
        Some(v) => version_model(&client, &key, v).await.unwrap_or_default(),
        None => BusinessOntology::default(),
    };
    client
        .execute("UPDATE llmwiki_di_ontology SET status = 'archived' WHERE project_key = $1 AND status = 'approved'", &[&key])
        .await
        .map_err(|e| db("archive ontology", e))?;
    client
        .execute(
            "UPDATE llmwiki_di_ontology SET status = 'approved', approved_by = $2, approved_at = now() WHERE project_key = $1 AND status = 'draft'",
            &[&key, &user],
        )
        .await
        .map_err(|e| db("approve ontology", e))?;
    write_ontology_file(project_path, &model)?;
    let mapped = map_tables_to_connectors(project_path, &model).await?;
    Ok(json!({ "changes": summarize_diff(&before, &model), "tablesMapped": mapped }))
}

/// The extraction model (`ontology.json`) from the business ontology. Keeps
/// relations already marked functional there.
pub fn extraction_ontology(model: &BusinessOntology, existing: Option<&crate::commands::knowledge_graph::Ontology>) -> crate::commands::knowledge_graph::Ontology {
    use crate::commands::knowledge_graph::{Ontology, OntologyTerm};
    let functional = |name: &str| existing.is_some_and(|o| o.relations.iter().any(|r| r.functional && r.name.eq_ignore_ascii_case(name)));
    let mut instructions = model.instructions.trim().to_string();
    let synonyms: Vec<String> = model
        .entities
        .iter()
        .filter(|e| !e.synonyms.is_empty())
        .map(|e| format!("{} (also called {})", e.name, e.synonyms.join(", ")))
        .collect();
    if !synonyms.is_empty() {
        instructions = format!("{instructions}\nSynonyms: {}.", synonyms.join("; ")).trim().to_string();
    }
    for rule in &model.rules {
        instructions = format!("{instructions}\nRule {}: {}", rule.name, rule.description).trim().to_string();
    }
    Ontology {
        entity_types: model
            .entities
            .iter()
            .map(|e| OntologyTerm {
                name: e.name.clone(),
                description: if e.parent.is_empty() { e.description.clone() } else { format!("{} (a kind of {})", e.description, e.parent) },
                functional: false,
            })
            .collect(),
        relations: model
            .relations
            .iter()
            .map(|r| OntologyTerm {
                name: r.name.clone(),
                description: format!("{} {} {}{}", r.from, r.name, r.to, if r.description.is_empty() { String::new() } else { format!(": {}", r.description) }),
                functional: functional(&r.name) || r.cardinality == "many-to-one" || r.cardinality == "one-to-one",
            })
            .collect(),
        instructions,
    }
}

fn write_ontology_file(project_path: &str, model: &BusinessOntology) -> Result<(), String> {
    use crate::commands::knowledge_graph::{load_ontology, ONTOLOGY_FILE};
    let ontology = extraction_ontology(model, load_ontology(project_path).as_ref());
    let path = std::path::Path::new(project_path).join(ONTOLOGY_FILE);
    let text = serde_json::to_string_pretty(&ontology).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Name the graph entities of mapped tables by their business entity: set
/// `records.<table>.entity_type` on the connector; takes effect next run.
async fn map_tables_to_connectors(project_path: &str, model: &BusinessOntology) -> Result<usize, String> {
    let mut by_connector: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for e in &model.entities {
        for t in &e.tables {
            if let Some((connector, table)) = t.split_once('/') {
                by_connector.entry(connector.to_string()).or_default().push((table.to_string(), crate::commands::knowledge_graph::type_token(&e.name)));
            }
        }
    }
    // A relation backed by a key: rows of the key's table link to the
    // other end's rows (named as the relation when it runs from them), so
    // sync draws it even when the database never declared the key.
    let mut links: BTreeMap<String, Vec<(String, Value)>> = BTreeMap::new();
    for r in &model.relations {
        let Some((table_ref, column)) = r.via.rsplit_once('.') else { continue };
        let Some((connector, table)) = table_ref.split_once('/') else { continue };
        let owner = |name: &str| model.entities.iter().find(|e| e.name == name);
        let (Some(from), Some(to)) = (owner(&r.from), owner(&r.to)) else { continue };
        let (other, forward) = if from.tables.iter().any(|t| t == table_ref) {
            (to, true)
        } else if to.tables.iter().any(|t| t == table_ref) {
            (from, false)
        } else {
            continue;
        };
        let Some(target) = other.tables.iter().find_map(|t| t.split_once('/').filter(|(c, _)| *c == connector).map(|(_, t)| t.to_string())) else { continue };
        let mut link = json!({ "column": column, "table": target });
        if forward && !r.name.trim().is_empty() {
            link["predicate"] = json!(crate::commands::knowledge_graph::type_token(&r.name));
        }
        links.entry(connector.to_string()).or_default().push((table.to_string(), link));
    }
    let mut mapped = 0;
    for c in connectors::list(project_path).await? {
        if let Some(extra) = links.get(&c.connector) {
            let mut config = c.config.clone();
            let mut changed = false;
            if let Some(records) = config.as_object_mut().map(|o| o.entry("records").or_insert_with(|| json!({}))).and_then(Value::as_object_mut) {
                for (table, link) in extra {
                    let spec = records.entry(table.clone()).or_insert_with(|| json!({}));
                    let Some(spec) = spec.as_object_mut() else { continue };
                    let list = spec.entry("relations").or_insert_with(|| json!([]));
                    let Some(list) = list.as_array_mut() else { continue };
                    match list.iter_mut().find(|x| x.get("column") == link.get("column")) {
                        Some(existing) if existing == link => {}
                        Some(existing) => {
                            *existing = link.clone();
                            changed = true;
                        }
                        None => {
                            list.push(link.clone());
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                connectors::set_config(&c.id, project_path, &config).await?;
            }
        }
    }
    for c in connectors::list(project_path).await? {
        let Some(tables) = by_connector.get(&c.connector) else { continue };
        let mut config = c.config.clone();
        let Some(obj) = config.as_object_mut() else { continue };
        let records = obj.entry("records").or_insert_with(|| json!({}));
        let Some(records) = records.as_object_mut() else { continue };
        let mut changed = false;
        for (table, entity_type) in tables {
            let spec = records.entry(table.clone()).or_insert_with(|| json!({}));
            if let Some(spec) = spec.as_object_mut() {
                if spec.get("entity_type").and_then(Value::as_str) != Some(entity_type.as_str()) {
                    spec.insert("entity_type".into(), json!(entity_type));
                    changed = true;
                }
                mapped += 1;
            }
        }
        if changed {
            connectors::set_config(&c.id, project_path, &config).await?;
        }
    }
    Ok(mapped)
}

const PROPOSE_SYSTEM: &str = "You are a data architect. From the described tables (business names, concepts, roles, columns with \
meanings and kinds, foreign keys) and KPIs, propose a business ontology. Answer with JSON only: \
{\"entities\": [{\"name\": \"Customer\", \"description\": \"...\", \"synonyms\": [\"client\"], \"parent\": \"\", \"tables\": [\"connector/table\"], \
\"attributes\": [{\"name\": \"Country\", \"description\": \"...\", \"column\": \"connector/table.column\"}]}], \
\"relations\": [{\"name\": \"places\", \"from\": \"Customer\", \"to\": \"Sales Order\", \"cardinality\": \"one-to-many\", \"description\": \"...\", \"via\": \"connector/table.column\"}], \
\"metrics\": [{\"name\": \"Net Sales\", \"description\": \"...\", \"formula\": \"...\", \"columns\": [\"connector/table.column\"]}], \
\"rules\": [{\"name\": \"...\", \"description\": \"...\"}]}. \
Use business names (singular, Title Case). Map each table to at most one entity; link tables (pure many-to-many joins) become relations, not entities. \
Relations follow the foreign keys (a table's foreign key column: the table's entity → the referenced table's entity). Use only the tables and columns given.";

/// Draft an ontology from the catalog's business meaning (saved as the draft).
pub async fn propose(project_path: &str, user: &str, llm: &crate::agent::provider::LlmConfig) -> Result<Value, String> {
    let tables = catalog(project_path).await?;
    if tables.is_empty() {
        return Err("Scan a connector's schema first".into());
    }
    let brief: Vec<Value> = tables
        .iter()
        .map(|t| {
            json!({
                "table": format!("{}/{}", t.connector, t.table),
                "meaning": t.semantics,
                "foreignKeys": t.info.get("foreignKeys"),
                "columns": t.info.get("columns").and_then(Value::as_array).map(|cols| cols.iter().filter_map(|c| {
                    let name = c.get("name")?.as_str()?;
                    Some(json!({ "name": name, "meaning": t.columns.get(name) }))
                }).collect::<Vec<_>>()),
            })
        })
        .collect();
    let prompt = json!({ "tables": brief, "kpis": kpis(project_path).await? }).to_string();
    let client = crate::agent::provider::LlmClient::new(llm.clone())?.structured_task_config(6_000);
    let raw = client.generate_text(PROPOSE_SYSTEM, &prompt, &[]).await?;
    let answer = json_object(&raw).ok_or("The model did not return an ontology")?;
    let mut model: BusinessOntology = serde_json::from_value(answer).map_err(|e| format!("the proposed ontology does not fit: {e}"))?;
    ground_ontology(&mut model, &tables);
    let saved = save_draft(project_path, user, &model, "proposed from the schema").await?;
    Ok(json!({ "model": model, "problems": saved["problems"] }))
}

/// Drop table and column references the catalog does not have.
pub fn ground_ontology(model: &mut BusinessOntology, tables: &[CatalogTable]) {
    let known_tables: BTreeSet<String> = tables.iter().map(|t| format!("{}/{}", t.connector, t.table)).collect();
    let known_column = |reference: &str| -> bool {
        reference.rsplit_once('.').is_some_and(|(table, column)| {
            tables.iter().any(|t| format!("{}/{}", t.connector, t.table) == table && column_types(&t.info).contains_key(column))
        })
    };
    for e in &mut model.entities {
        e.tables.retain(|t| known_tables.contains(t));
        for a in &mut e.attributes {
            if !a.column.is_empty() && !known_column(&a.column) {
                a.column.clear();
            }
        }
    }
    for r in &mut model.relations {
        if !r.via.is_empty() && !known_column(&r.via) {
            r.via.clear();
        }
    }
    for m in &mut model.metrics {
        m.columns.retain(|c| known_column(c));
    }
}

// ── 6. Requirement-based discovery ─────────────────────────────────────

const RECOMMEND_SYSTEM: &str = "You help business people find the data that answers their question. You are given the data catalog \
(tables with business meaning, columns with kinds, foreign keys, row counts), KPIs and the approved business ontology. \
Answer with JSON only: {\"summary\": \"two sentences\", \
\"concepts\": [{\"name\": \"Inventory\", \"why\": \"...\", \"entity\": \"ontology entity or empty\"}], \
\"tables\": [{\"table\": \"connector/table\", \"why\": \"...\", \"priority\": \"high|medium|low\", \"columns\": [\"column\"]}], \
\"joins\": [{\"from\": \"connector/table.column\", \"to\": \"connector/table.column\"}], \
\"metrics\": [{\"name\": \"...\", \"formula\": \"...\", \"why\": \"...\"}], \
\"missing\": [{\"data\": \"Marketing campaigns\", \"why\": \"...\", \"suggestedSource\": \"e.g. the marketing platform\"}], \
\"investigations\": [{\"step\": \"Compare stock-outs with the sales drop by store\", \"hypothesis\": \"Sales fell where products were out of stock\", \"uses\": [\"connector/table\"]}]}. \
Recommend only tables and columns from the catalog; name data the question needs but the catalog lacks under missing. \
Investigations are hypotheses to check, never conclusions: do not claim a cause.";

/// Tables, columns, joins, measures, gaps and investigation steps for a
/// business question, grounded in the catalog.
pub async fn recommend(project_path: &str, question: &str, llm: &crate::agent::provider::LlmConfig) -> Result<Value, String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("Describe the business question".into());
    }
    let tables = catalog(project_path).await?;
    if tables.is_empty() {
        return Err("Scan a connector's schema first, so there is a catalog to recommend from".into());
    }
    let approved = ontology(project_path).await?.get("approved").and_then(|v| v.get("version")).and_then(Value::as_i64);
    let model = match approved {
        Some(v) => version_model(&client().await?, &project_key(project_path), v as i32).await.ok(),
        None => None,
    };
    let brief: Vec<Value> = tables
        .iter()
        .map(|t| {
            json!({
                "table": format!("{}/{}", t.connector, t.table),
                "rows": t.info.get("rows"),
                "meaning": t.semantics.as_ref().map(|s| json!({ "name": s.get("businessName"), "description": s.get("description"), "role": s.get("role") })),
                "foreignKeys": t.info.get("foreignKeys"),
                "columns": t.info.get("columns").and_then(Value::as_array).map(|cols| cols.iter().filter_map(|c| {
                    let name = c.get("name")?.as_str()?;
                    let meaning = t.columns.get(name);
                    Some(json!({ "name": name, "type": c.get("type"), "kind": meaning.and_then(|m| m.get("kind")), "meaning": meaning.and_then(|m| m.get("businessName")) }))
                }).collect::<Vec<_>>()),
            })
        })
        .collect();
    let prompt = json!({ "question": question, "catalog": brief, "kpis": kpis(project_path).await?, "ontology": model }).to_string();
    let client = crate::agent::provider::LlmClient::new(llm.clone())?.structured_task_config(4_000);
    let raw = client.generate_text(RECOMMEND_SYSTEM, &prompt, &[]).await?;
    let answer = json_object(&raw).ok_or("The model did not return recommendations")?;
    Ok(ground_recommendation(answer, &tables))
}

/// Keep only catalog tables, columns and joins; note what was dropped.
pub fn ground_recommendation(mut answer: Value, tables: &[CatalogTable]) -> Value {
    let find = |name: &str| tables.iter().find(|t| format!("{}/{}", t.connector, t.table) == name || t.table == name);
    let mut dropped: Vec<String> = Vec::new();
    if let Some(list) = answer.get_mut("tables").and_then(Value::as_array_mut) {
        list.retain_mut(|t| {
            let name = t.get("table").and_then(Value::as_str).unwrap_or("").to_string();
            match find(&name) {
                Some(table) => {
                    let full = format!("{}/{}", table.connector, table.table);
                    let known = column_types(&table.info);
                    if let Some(obj) = t.as_object_mut() {
                        obj.insert("table".into(), json!(full));
                        obj.insert("businessName".into(), table.semantics.as_ref().and_then(|s| s.get("businessName")).cloned().unwrap_or(Value::Null));
                        obj.insert("rows".into(), table.info.get("rows").cloned().unwrap_or(Value::Null));
                        if let Some(cols) = obj.get_mut("columns").and_then(Value::as_array_mut) {
                            cols.retain(|c| c.as_str().is_some_and(|c| known.contains_key(c)));
                        }
                        let priority = obj.get("priority").and_then(Value::as_str).unwrap_or("medium");
                        if !["high", "medium", "low"].contains(&priority) {
                            obj.insert("priority".into(), json!("medium"));
                        }
                    }
                    true
                }
                None => {
                    dropped.push(name);
                    false
                }
            }
        });
    }
    let column_known = |reference: &str| {
        reference.rsplit_once('.').is_some_and(|(table, column)| find(table).is_some_and(|t| column_types(&t.info).contains_key(column)))
    };
    if let Some(joins) = answer.get_mut("joins").and_then(Value::as_array_mut) {
        joins.retain(|j| {
            let ok = ["from", "to"].iter().all(|k| j.get(*k).and_then(Value::as_str).is_some_and(column_known));
            if !ok {
                dropped.push(j.to_string());
            }
            ok
        });
    }
    // Every foreign key between two recommended tables is a join the reader needs,
    // whether or not the model named it.
    let chosen: Vec<String> = answer.get("tables").and_then(Value::as_array).into_iter().flatten().filter_map(|t| t.get("table").and_then(Value::as_str).map(str::to_string)).collect();
    let mut have: BTreeSet<(String, String)> = BTreeSet::new();
    for j in answer.get("joins").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(a), Some(b)) = (j.get("from").and_then(Value::as_str), j.get("to").and_then(Value::as_str)) {
            have.insert((a.to_string(), b.to_string()));
            have.insert((b.to_string(), a.to_string()));
        }
    }
    let mut added = Vec::new();
    for t in tables {
        let full = format!("{}/{}", t.connector, t.table);
        if !chosen.contains(&full) {
            continue;
        }
        for fk in t.info.get("foreignKeys").and_then(Value::as_array).into_iter().flatten() {
            let target = format!("{}/{}", t.connector, fk.get("table").and_then(Value::as_str).unwrap_or(""));
            if !chosen.contains(&target) {
                continue;
            }
            let cols: Vec<&str> = fk.get("columns").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            let refs: Vec<&str> = fk.get("refColumns").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            for (i, col) in cols.iter().enumerate() {
                let from = format!("{full}.{col}");
                let to = format!("{target}.{}", refs.get(i).copied().unwrap_or(col));
                if have.insert((from.clone(), to.clone())) {
                    have.insert((to.clone(), from.clone()));
                    added.push(json!({ "from": from, "to": to, "source": "foreign key" }));
                }
            }
        }
    }
    if let Some(joins) = answer.get_mut("joins").and_then(Value::as_array_mut) {
        joins.extend(added);
    } else if !added.is_empty() {
        answer["joins"] = json!(added);
    }
    if let Some(obj) = answer.as_object_mut() {
        for key in ["concepts", "metrics", "missing", "investigations", "joins", "tables"] {
            if !obj.get(key).is_some_and(Value::is_array) {
                obj.insert(key.into(), json!([]));
            }
        }
        obj.insert("dropped".into(), json!(dropped));
        obj.insert("note".into(), json!("Investigation steps are hypotheses to check, not proven causes."));
    }
    answer
}

// ── 7. Lineage ─────────────────────────────────────────────────────────

/// Source → table → business entity → graph, table → table, metric → columns.
pub async fn lineage(project_path: &str) -> Result<Value, String> {
    let tables = catalog(project_path).await?;
    let key = project_key(project_path);
    let client = client().await?;
    let mut synced: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut entities: BTreeMap<(String, String), Map<String, Value>> = BTreeMap::new();
    if let Ok(rows) = client
        .query("SELECT connector, table_name, count(*) FROM llmwiki_record_rows WHERE project_key = $1 GROUP BY 1, 2", &[&key])
        .await
    {
        for r in rows {
            synced.insert((r.get(0), r.get(1)), r.get(2));
        }
    }
    if let Ok(rows) = client
        .query(
            "SELECT split_part(r.record_key, ' ', 2), split_part(r.record_key, ' ', 3), e.entity_type, count(*) \
             FROM llmwiki_kg_records r JOIN llmwiki_kg_entities e ON e.id = r.entity_id \
             WHERE r.project_key = $1 AND r.record_key LIKE 'record %' GROUP BY 1, 2, 3",
            &[&key],
        )
        .await
    {
        for r in rows {
            entities.entry((r.get(0), r.get(1))).or_default().insert(r.get::<_, String>(2), json!(r.get::<_, i64>(3)));
        }
    }
    let state = ontology(project_path).await?;
    let model: Option<BusinessOntology> = match state.pointer("/approved/version").and_then(Value::as_i64) {
        Some(v) => version_model(&client, &key, v as i32).await.ok(),
        None => None,
    };
    let entity_of = |full: &str| model.as_ref().and_then(|m| m.entities.iter().find(|e| e.tables.iter().any(|t| t == full)).map(|e| e.name.clone()));
    let connectors_list = connectors::list(project_path).await.unwrap_or_default();
    let sources: Vec<Value> = connectors_list
        .iter()
        .filter(|c| tables.iter().any(|t| t.connector_id == c.id) || c.mode == "records")
        .map(|c| json!({ "id": c.id, "connector": c.connector, "name": c.name, "kind": c.kind, "lastRun": c.last_finished_at, "status": c.status }))
        .collect();
    let table_nodes: Vec<Value> = tables
        .iter()
        .map(|t| {
            let full = format!("{}/{}", t.connector, t.table);
            json!({
                "table": full,
                "connector": t.connector,
                "businessName": t.semantics.as_ref().and_then(|s| s.get("businessName")),
                "role": t.semantics.as_ref().and_then(|s| s.get("role")),
                "rows": t.info.get("rows"),
                "syncedRows": synced.get(&(t.connector.clone(), t.table.clone())),
                "entity": entity_of(&full),
                "graphEntities": entities.get(&(t.connector.clone(), t.table.clone())),
                "foreignKeys": t.info.get("foreignKeys"),
            })
        })
        .collect();
    let mut table_links = Vec::new();
    for t in &tables {
        for fk in t.info.get("foreignKeys").and_then(Value::as_array).into_iter().flatten() {
            if let Some(target) = fk.get("table").and_then(Value::as_str) {
                table_links.push(json!({
                    "from": format!("{}/{}", t.connector, t.table),
                    "to": format!("{}/{target}", t.connector),
                    "columns": fk.get("columns"),
                }));
            }
        }
    }
    Ok(json!({
        "sources": sources,
        "tables": table_nodes,
        "tableLinks": table_links,
        "ontology": model,
        "ontologyVersion": state.pointer("/approved/version"),
        "kpis": kpis(project_path).await?,
    }))
}

/// Everything the Data view opens with.
pub async fn overview(project_path: &str) -> Result<Value, String> {
    let tables = catalog(project_path).await?;
    let described = tables.iter().filter(|t| t.semantics.is_some()).count();
    let verified = tables.iter().filter(|t| t.semantics.as_ref().is_some_and(|s| s.get("status").and_then(Value::as_str) != Some("inferred"))).count();
    // Only sources that can describe their tables can be scanned.
    let kinds = connectors::catalog().await.ok().and_then(|c| c.get("kinds").cloned()).unwrap_or(json!([]));
    let can_discover = |kind: &str| {
        kinds.as_array().into_iter().flatten().find(|k| k.get("id").and_then(Value::as_str) == Some(kind)).is_none_or(|k| {
            k.get("probes").and_then(Value::as_array).is_some_and(|p| p.iter().any(|x| x == "discover"))
        })
    };
    let scannable: Vec<connectors::Connector> = connectors::list(project_path).await?.into_iter().filter(|c| can_discover(&c.kind)).collect();
    Ok(json!({
        "connectors": scannable,
        "tables": tables,
        "described": described,
        "verified": verified,
        "changes": changes(project_path, 50).await?,
        "kpis": kpis(project_path).await?,
        "ontology": ontology(project_path).await?,
        "keys": super::data_keys::list(project_path).await?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpretation_batches_follow_column_counts() {
        let table = |name: &str, cols: usize| CatalogTable {
            table: name.into(),
            info: json!({ "columns": (0..cols).map(|i| json!({ "name": format!("c{i}") })).collect::<Vec<_>>() }),
            ..Default::default()
        };
        let tables = vec![table("a", 30), table("b", 25), table("c", 10), table("wide", 90), table("d", 5), table("e", 5)];
        let names = |b: &Vec<&CatalogTable>| b.iter().map(|t| t.table.clone()).collect::<Vec<_>>();
        let batches: Vec<Vec<String>> = interpret_batches(&tables).iter().map(names).collect();
        assert_eq!(batches, vec![vec!["a", "b"], vec!["c"], vec!["wide"], vec!["d", "e"]]);
        let many: Vec<CatalogTable> = (0..8).map(|i| table(&format!("t{i}"), 1)).collect();
        assert_eq!(interpret_batches(&many).iter().map(Vec::len).collect::<Vec<_>>(), vec![6, 2]);
    }

    fn table(connector: &str, name: &str, columns: &[(&str, &str)], fks: Value) -> CatalogTable {
        CatalogTable {
            connector_id: format!("con_{connector}"),
            connector: connector.into(),
            table: name.into(),
            info: json!({ "name": name, "columns": columns.iter().map(|(n, t)| json!({"name": n, "type": t})).collect::<Vec<_>>(), "foreignKeys": fks, "rows": 10 }),
            ..Default::default()
        }
    }

    #[test]
    fn schema_changes_are_named() {
        let before = json!({ "columns": [{"name": "id", "type": "INTEGER"}, {"name": "amt", "type": "INTEGER"}, {"name": "old", "type": "TEXT"}], "foreignKeys": [] });
        let after = json!({ "columns": [{"name": "id", "type": "INTEGER"}, {"name": "amt", "type": "NUMERIC"}, {"name": "status", "type": "TEXT"}], "foreignKeys": [{"columns": ["c"], "table": "customers"}] });
        let changes: Vec<String> = diff_table(&before, &after).into_iter().map(|(c, d)| format!("{c}: {d}")).collect();
        assert_eq!(changes, vec!["type_changed: amt: INTEGER → NUMERIC", "column_added: status (TEXT)", "column_removed: old", "keys_changed: foreign keys changed"]);
        assert!(diff_table(&before, &before).is_empty());
    }

    #[test]
    fn ontologies_are_checked_before_approval() {
        let mut model = BusinessOntology {
            entities: vec![
                OntEntity { name: "Customer".into(), tables: vec!["shop/customers".into()], ..Default::default() },
                OntEntity { name: "Sales Order".into(), tables: vec!["shop/orders".into()], parent: "Transaction".into(), ..Default::default() },
                OntEntity { name: "customer".into(), ..Default::default() },
            ],
            relations: vec![OntRelation { name: "places".into(), from: "Customer".into(), to: "Order".into(), cardinality: "lots".into(), ..Default::default() }],
            ..Default::default()
        };
        let problems = validate_ontology(&model).join(" | ");
        assert!(problems.contains("entity customer is defined twice"), "{problems}");
        assert!(problems.contains("parent Transaction is not an entity"), "{problems}");
        assert!(problems.contains("Order is not an entity"), "{problems}");
        assert!(problems.contains("cardinality must be"), "{problems}");
        model.entities.pop();
        model.entities[1].parent.clear();
        model.relations[0].to = "Sales Order".into();
        model.relations[0].cardinality = "one-to-many".into();
        assert!(validate_ontology(&model).is_empty());
        model.entities[1].tables.push("shop/customers".into());
        assert!(validate_ontology(&model)[0].contains("mapped to both"));
    }

    #[test]
    fn versions_are_summarized_and_extraction_follows_the_model() {
        let before = BusinessOntology { entities: vec![OntEntity { name: "Customer".into(), ..Default::default() }], ..Default::default() };
        let after = BusinessOntology {
            entities: vec![
                OntEntity { name: "Customer".into(), description: "Buys from us".into(), synonyms: vec!["client".into()], ..Default::default() },
                OntEntity { name: "Sales Order".into(), parent: "Customer".into(), ..Default::default() },
            ],
            relations: vec![OntRelation { name: "placed_by".into(), from: "Sales Order".into(), to: "Customer".into(), cardinality: "many-to-one".into(), ..Default::default() }],
            rules: vec![OntRule { name: "Currency".into(), description: "Amounts are in EUR".into() }],
            ..Default::default()
        };
        assert_eq!(summarize_diff(&before, &after), vec!["added entity Sales Order", "added relation placed_by", "changed Customer"]);
        let extraction = extraction_ontology(&after, None);
        assert_eq!(extraction.entity_types[1].description, " (a kind of Customer)");
        assert!(extraction.relations[0].functional, "many-to-one holds one value at a time");
        assert!(extraction.instructions.contains("Customer (also called client)"));
        assert!(extraction.instructions.contains("Rule Currency: Amounts are in EUR"));
    }

    #[test]
    fn recommendations_and_proposals_stay_in_the_catalog() {
        let tables = vec![
            table("shop", "orders", &[("id", "INTEGER"), ("amount", "NUMERIC"), ("customer_id", "TEXT")], json!([{"columns": ["customer_id"], "table": "customers"}])),
            table("shop", "customers", &[("id", "TEXT"), ("country", "TEXT")], json!([])),
        ];
        let answer = json!({
            "summary": "s",
            "tables": [
                {"table": "orders", "why": "sales", "priority": "urgent", "columns": ["amount", "made_up"]},
                {"table": "shop/marketing", "why": "invented"}
            ],
            "joins": [{"from": "shop/orders.customer_id", "to": "shop/customers.id"}, {"from": "shop/orders.store_id", "to": "shop/stores.id"}],
            "investigations": [{"step": "compare", "hypothesis": "h"}]
        });
        let grounded = ground_recommendation(answer, &tables);
        assert_eq!(grounded["tables"].as_array().unwrap().len(), 1);
        assert_eq!(grounded["tables"][0]["table"], "shop/orders");
        assert_eq!(grounded["tables"][0]["columns"], json!(["amount"]));
        assert_eq!(grounded["tables"][0]["priority"], "medium");
        assert_eq!(grounded["joins"].as_array().unwrap().len(), 1);
        let only_tables = json!({ "tables": [{"table": "shop/orders"}, {"table": "shop/customers"}] });
        let joined = ground_recommendation(only_tables, &tables);
        assert_eq!(joined["joins"], json!([{"from": "shop/orders.customer_id", "to": "shop/customers.customer_id", "source": "foreign key"}]), "foreign keys between chosen tables are joins");
        assert_eq!(grounded["dropped"].as_array().unwrap().len(), 2);
        assert_eq!(grounded["missing"], json!([]));
        assert!(grounded["note"].as_str().unwrap().contains("hypotheses"));

        let mut model = BusinessOntology {
            entities: vec![OntEntity {
                name: "Sales Order".into(),
                tables: vec!["shop/orders".into(), "shop/ghost".into()],
                attributes: vec![OntAttribute { name: "Amount".into(), column: "shop/orders.amount".into(), ..Default::default() }, OntAttribute { name: "X".into(), column: "shop/orders.nope".into(), ..Default::default() }],
                ..Default::default()
            }],
            relations: vec![OntRelation { name: "placed_by".into(), via: "shop/orders.customer_id".into(), ..Default::default() }],
            metrics: vec![OntMetric { name: "Sales".into(), columns: vec!["shop/orders.amount".into(), "shop/x.y".into()], ..Default::default() }],
            ..Default::default()
        };
        ground_ontology(&mut model, &tables);
        assert_eq!(model.entities[0].tables, vec!["shop/orders"]);
        assert_eq!(model.entities[0].attributes[1].column, "");
        assert_eq!(model.relations[0].via, "shop/orders.customer_id");
        assert_eq!(model.metrics[0].columns, vec!["shop/orders.amount"]);
    }

    #[test]
    fn model_answers_yield_their_json() {
        assert_eq!(json_object("Here you go:\n```json\n{\"a\": 1}\n```"), Some(json!({"a": 1})));
        assert_eq!(json_object("no json"), None);
    }
}
