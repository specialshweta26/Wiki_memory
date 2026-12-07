//! Syncing records from outside sources (dlt pipelines, scripts) into a
//! project's sources, idempotently. See plans/dlt-integration.md.
//!
//! `POST /projects/{id}/sync/{connector}` takes a batch for one table:
//! records to add or update, and ids to forget. A ledger keyed by
//! (project, connector, table, external id) remembers each record's file and
//! a hash of its content, so
//!
//! - a record sent again unchanged is a no-op (`unchanged`): retried batches
//!   and re-runs after lost pipeline state never duplicate anything;
//! - a new or changed record is written to
//!   `raw/sources/<connector>/<table>/…/<title>-<id hash>.md` (one Markdown
//!   file with its provenance in frontmatter) and queued for ingest;
//! - a deleted record's file is removed and queued for the delete cascade
//!   (its wiki pages, passages and graph facts go too).
//!
//! The file of a record never moves once written, so a renamed page updates
//! in place instead of leaving its old wiki pages behind.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::source_index::{active_client, project_key, sha256_hex};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_source_sync (
    project_key  text        NOT NULL,
    connector    text        NOT NULL,
    table_name   text        NOT NULL,
    external_id  text        NOT NULL,
    path         text        NOT NULL,
    content_hash text        NOT NULL,
    updated_at   timestamptz,
    synced_at    timestamptz NOT NULL DEFAULT now(),
    deleted_at   timestamptz,
    PRIMARY KEY (project_key, connector, table_name, external_id)
);
-- The full load (snapshot run) that last sent the record; finish_snapshot
-- forgets records a run did not send.
ALTER TABLE llmwiki_source_sync ADD COLUMN IF NOT EXISTS last_run text;
"#;

/// Records per request (a dlt batch is usually 50).
pub const MAX_BATCH: usize = 500;
const MAX_ID_CHARS: usize = 512;
const MAX_CONTENT_CHARS: usize = 2_000_000;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDocument {
    pub id: String,
    #[serde(default)]
    pub title: String,
    /// The document text (Markdown preferred). `text` is accepted too.
    #[serde(default, alias = "text")]
    pub content: String,
    #[serde(default)]
    pub url: Option<String>,
    /// When it last changed upstream (any format; kept as given).
    #[serde(default)]
    pub updated_at: Option<String>,
    /// Folder under the table, "Handbook/HR" (used as the ingest folder context).
    #[serde(default)]
    pub folder: Option<String>,
    /// Anything else about the record; kept in frontmatter.
    #[serde(default)]
    pub metadata: Option<Value>,
    /// "records" for rows synced as graph facts (`sync_records`): the file
    /// is marked so ingest only indexes its passages.
    #[serde(skip)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequest {
    #[serde(default = "default_table")]
    pub table: String,
    #[serde(default)]
    pub upserts: Vec<SyncDocument>,
    /// External ids removed upstream.
    #[serde(default)]
    pub deletes: Vec<String>,
    /// A full load's id: every record sent is stamped with it, and
    /// `finish_snapshot` then removes the table's records that were not.
    #[serde(default)]
    pub run_id: Option<String>,
}

/// `POST …/sync/{connector}/finish`: end a full load of one table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotFinish {
    #[serde(default = "default_table")]
    pub table: String,
    pub run_id: String,
    /// Allow a run that sent nothing to remove everything (refused otherwise).
    #[serde(default)]
    pub allow_empty: bool,
}

fn default_table() -> String {
    "items".to_string()
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncItemResult {
    pub id: String,
    /// added, updated, unchanged, deleted, unknown (delete of an id never synced) or error.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A source file to queue, project-relative, with its folder context.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QueuedSource {
    pub path: String,
    pub folder_context: String,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncOutcome {
    pub results: Vec<SyncItemResult>,
    /// Written files to ingest.
    pub ingest: Vec<QueuedSource>,
    /// Removed files whose wiki pages, passages and graph facts must go.
    pub delete: Vec<QueuedSource>,
}

/// Connector and table names: lowercase letters, digits, `_` and `-`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// A file-name-safe slug of a title (letters and digits of any script kept).
pub(crate) fn slug(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in text.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

/// Project-relative path for a new record: stable for its id.
pub fn record_path(connector: &str, table: &str, doc: &SyncDocument) -> String {
    let mut dir = format!("raw/sources/{connector}/{table}");
    if let Some(folder) = doc.folder.as_deref() {
        for part in folder.split('/').map(|p| slug(p, 60)).filter(|p| !p.is_empty()).take(6) {
            dir.push('/');
            dir.push_str(&part);
        }
    }
    let name = slug(&doc.title, 80);
    let id_hash: String = sha256_hex(&doc.id).chars().take(10).collect();
    if name.is_empty() {
        format!("{dir}/{id_hash}.md")
    } else {
        format!("{dir}/{name}-{id_hash}.md")
    }
}

/// What makes a record "changed": its text, title, link, folder and metadata
/// (not its timestamp, which moves on edits that change nothing we keep).
pub fn content_hash(doc: &SyncDocument) -> String {
    let metadata = doc.metadata.as_ref().map(Value::to_string).unwrap_or_default();
    sha256_hex(&format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        doc.title.trim(),
        doc.content,
        doc.url.as_deref().unwrap_or(""),
        doc.folder.as_deref().unwrap_or(""),
        metadata
    ))
}

fn yaml_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string())
}

/// The Markdown file for a record: provenance in frontmatter, then the text.
pub fn render_record(connector: &str, table: &str, doc: &SyncDocument) -> String {
    let mut out = String::from("---\n");
    let title = if doc.title.trim().is_empty() { doc.id.as_str() } else { doc.title.trim() };
    out.push_str(&format!("title: {}\n", yaml_string(title)));
    out.push_str(&format!("source_connector: {connector}\nsource_table: {table}\n"));
    if let Some(mode) = doc.mode.as_deref() {
        out.push_str(&format!("source_mode: {mode}\n"));
    }
    out.push_str(&format!("external_id: {}\n", yaml_string(&doc.id)));
    if let Some(url) = doc.url.as_deref().filter(|u| !u.trim().is_empty()) {
        out.push_str(&format!("url: {}\n", yaml_string(url.trim())));
    }
    if let Some(updated) = doc.updated_at.as_deref().filter(|u| !u.trim().is_empty()) {
        out.push_str(&format!("updated_at: {}\n", yaml_string(updated.trim())));
    }
    if let Some(meta) = doc.metadata.as_ref().filter(|m| !m.is_null()) {
        out.push_str(&format!("metadata: {meta}\n"));
    }
    out.push_str("---\n\n");
    let body = doc.content.trim();
    if !doc.title.trim().is_empty() && !body.starts_with('#') {
        out.push_str(&format!("# {}\n\n", doc.title.trim()));
    }
    out.push_str(body);
    out.push('\n');
    out
}

fn check_request(connector: &str, req: &SyncRequest) -> Result<(), String> {
    if !valid_name(connector) {
        return Err(format!("connector must be lowercase letters, digits, _ or - (got {connector:?})"));
    }
    if !valid_name(&req.table) {
        return Err(format!("table must be lowercase letters, digits, _ or - (got {:?})", req.table));
    }
    if req.upserts.len() + req.deletes.len() > MAX_BATCH {
        return Err(format!("at most {MAX_BATCH} records per request"));
    }
    Ok(())
}

fn check_record(doc: &SyncDocument) -> Result<(), String> {
    if doc.id.trim().is_empty() {
        return Err("id is required".to_string());
    }
    if doc.id.chars().count() > MAX_ID_CHARS {
        return Err(format!("id is longer than {MAX_ID_CHARS} characters"));
    }
    if doc.content.trim().is_empty() && doc.title.trim().is_empty() {
        return Err("content or title is required".to_string());
    }
    if doc.content.chars().count() > MAX_CONTENT_CHARS {
        return Err(format!("content is longer than {MAX_CONTENT_CHARS} characters"));
    }
    Ok(())
}

fn folder_context(connector: &str, table: &str, doc: &SyncDocument) -> String {
    match doc.folder.as_deref().filter(|f| !f.trim().is_empty()) {
        Some(folder) => format!("{connector} > {table} > {}", folder.trim().replace('/', " > ")),
        None => format!("{connector} > {table}"),
    }
}

/// Apply one batch: write new and changed records, remove deleted ones, and
/// say which files to ingest and which to run the delete cascade for.
pub async fn sync_documents(project_path: &str, connector: &str, req: &SyncRequest) -> Result<SyncOutcome, String> {
    check_request(connector, req)?;
    let client = active_client().await?;
    crate::commands::source_index::ensure_once(&client, "source_sync", SCHEMA_SQL).await.map_err(|err| format!("source sync schema: {err}"))?;
    let key = project_key(project_path);
    let table = req.table.as_str();
    let root = Path::new(project_path);
    let mut outcome = SyncOutcome::default();

    for doc in &req.upserts {
        if let Err(error) = check_record(doc) {
            outcome.results.push(SyncItemResult { id: doc.id.clone(), status: "error".into(), path: None, error: Some(error) });
            continue;
        }
        let hash = content_hash(doc);
        let known = client
            .query_opt(
                "SELECT path, content_hash, deleted_at IS NOT NULL FROM llmwiki_source_sync \
                 WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND external_id = $4",
                &[&key, &connector, &table, &doc.id],
            )
            .await
            .map_err(|err| format!("source sync lookup: {err}"))?;
        let (path, status) = match &known {
            Some(row) if row.get::<_, String>(1) == hash && !row.get::<_, bool>(2) && root.join(row.get::<_, String>(0)).exists() => {
                if let Some(run) = req.run_id.as_deref() {
                    client
                        .execute(
                            "UPDATE llmwiki_source_sync SET last_run = $5 \
                             WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND external_id = $4",
                            &[&key, &connector, &table, &doc.id, &run],
                        )
                        .await
                        .map_err(|err| format!("source sync stamp: {err}"))?;
                }
                outcome.results.push(SyncItemResult { id: doc.id.clone(), status: "unchanged".into(), path: Some(row.get(0)), error: None });
                continue;
            }
            Some(row) => (row.get::<_, String>(0), if row.get::<_, bool>(2) { "added" } else { "updated" }),
            None => (record_path(connector, table, doc), "added"),
        };
        let abs = root.join(&path);
        let written = abs
            .parent()
            .map(std::fs::create_dir_all)
            .unwrap_or(Ok(()))
            .and_then(|_| std::fs::write(&abs, render_record(connector, table, doc)));
        if let Err(err) = written {
            outcome.results.push(SyncItemResult { id: doc.id.clone(), status: "error".into(), path: Some(path), error: Some(err.to_string()) });
            continue;
        }
        client
            .execute(
                "INSERT INTO llmwiki_source_sync (project_key, connector, table_name, external_id, path, content_hash, updated_at, synced_at, deleted_at, last_run) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7::text::timestamptz, now(), NULL, $8) \
                 ON CONFLICT (project_key, connector, table_name, external_id) DO UPDATE \
                 SET path = EXCLUDED.path, content_hash = EXCLUDED.content_hash, updated_at = EXCLUDED.updated_at, synced_at = now(), \
                 deleted_at = NULL, last_run = COALESCE(EXCLUDED.last_run, llmwiki_source_sync.last_run)",
                &[&key, &connector, &table, &doc.id, &path, &hash, &parsed_time(doc.updated_at.as_deref()), &req.run_id],
            )
            .await
            .map_err(|err| format!("source sync save: {err}"))?;
        outcome.ingest.push(QueuedSource { path: path.clone(), folder_context: folder_context(connector, table, doc) });
        outcome.results.push(SyncItemResult { id: doc.id.clone(), status: status.into(), path: Some(path), error: None });
    }

    if !req.deletes.is_empty() {
        // One statement marks them all deleted; the cleanup below then runs
        // once for the batch, not once per record.
        let rows = client
            .query(
                "UPDATE llmwiki_source_sync SET deleted_at = now(), synced_at = now() \
                 WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND external_id = ANY($4) AND deleted_at IS NULL \
                 RETURNING external_id, path",
                &[&key, &connector, &table, &req.deletes],
            )
            .await
            .map_err(|err| format!("source sync delete: {err}"))?;
        let found: std::collections::HashMap<String, String> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        let (ids, paths): (Vec<String>, Vec<String>) = found.iter().map(|(id, path)| (id.clone(), path.clone())).unzip();
        // Gone from disk at once, and from search and the graph at once
        // (records have no other trace; the queued cascade then removes
        // wiki pages and repeats this harmlessly).
        for path in &paths {
            let _ = std::fs::remove_file(root.join(path));
        }
        if let Err(err) = crate::commands::records_query::forget_rows(project_path, connector, table, &ids).await {
            eprintln!("[source-sync] row cleanup failed for {} rows: {err}", ids.len());
        }
        if let Err(err) = crate::commands::knowledge_graph::remove_sources_graph(project_path, &paths).await {
            eprintln!("[source-sync] graph cleanup failed for {} rows: {err}", paths.len());
        }
        if let Err(err) = crate::commands::source_index::remove_sources(project_path, &paths).await {
            eprintln!("[source-sync] passage cleanup failed for {} rows: {err}", paths.len());
        }
        for id in &req.deletes {
            match found.get(id) {
                Some(path) => {
                    outcome.delete.push(QueuedSource { path: path.clone(), folder_context: String::new() });
                    outcome.results.push(SyncItemResult { id: id.clone(), status: "deleted".into(), path: Some(path.clone()), error: None });
                }
                None => outcome.results.push(SyncItemResult { id: id.clone(), status: "unknown".into(), path: None, error: None }),
            }
        }
    }
    Ok(outcome)
}

/// End a full load: remove the table's records the run did not send (they
/// are gone upstream), as `deletes` would. Refuses when the run sent nothing,
/// unless `allow_empty`, so a failed or empty extraction cannot wipe a table.
pub async fn finish_snapshot(project_path: &str, connector: &str, req: &SnapshotFinish) -> Result<SyncOutcome, String> {
    check_request(connector, &SyncRequest { table: req.table.clone(), ..Default::default() })?;
    let run = req.run_id.trim();
    if run.is_empty() {
        return Err("runId is required".to_string());
    }
    let client = active_client().await?;
    crate::commands::source_index::ensure_once(&client, "source_sync", SCHEMA_SQL).await.map_err(|err| format!("source sync schema: {err}"))?;
    let key = project_key(project_path);
    let table = req.table.as_str();
    let seen: i64 = client
        .query_one(
            "SELECT count(*) FROM llmwiki_source_sync WHERE project_key = $1 AND connector = $2 AND table_name = $3 \
             AND last_run = $4 AND deleted_at IS NULL",
            &[&key, &connector, &table, &run],
        )
        .await
        .map_err(|err| format!("source sync snapshot: {err}"))?
        .get(0);
    if seen == 0 && !req.allow_empty {
        return Err("this run sent no records; refusing to remove everything (pass allowEmpty to confirm)".to_string());
    }
    let gone: Vec<String> = client
        .query(
            "SELECT external_id FROM llmwiki_source_sync WHERE project_key = $1 AND connector = $2 AND table_name = $3 \
             AND deleted_at IS NULL AND last_run IS DISTINCT FROM $4",
            &[&key, &connector, &table, &run],
        )
        .await
        .map_err(|err| format!("source sync snapshot: {err}"))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let deletes = SyncRequest { table: req.table.clone(), upserts: Vec::new(), deletes: gone, run_id: None };
    let mut outcome = SyncOutcome::default();
    for chunk in deletes.deletes.chunks(MAX_BATCH) {
        let part = sync_documents(project_path, connector, &SyncRequest { deletes: chunk.to_vec(), ..deletes.clone() }).await?;
        outcome.results.extend(part.results);
        outcome.delete.extend(part.delete);
    }
    Ok(outcome)
}

// ── Records mode ─────────────────────────────────────────────────────────

/// `POST …/records/{connector}`: rows of one table, written to the knowledge
/// graph directly (no LLM): each row an entity, each column a fact, each
/// foreign key a relation to the row it names (plans/dlt-integration.md,
/// phase 3). Rows go through the same ledger as documents, so unchanged rows
/// are skipped, deletes and snapshot runs work the same, and each row is
/// also a small source file whose passage is searchable.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordsRequest {
    #[serde(default = "default_table")]
    pub table: String,
    /// What a row is ("customer"); default: the table name made singular.
    #[serde(default)]
    pub entity_type: Option<String>,
    #[serde(default = "default_id_column")]
    pub id_column: String,
    /// The column naming the row; default: name, title, full_name, … else "<type> <id>".
    #[serde(default)]
    pub name_column: Option<String>,
    #[serde(default)]
    pub relations: Vec<RecordRelation>,
    /// Columns whose values are things of their own (country, status, team):
    /// each value becomes one shared entity that rows link to.
    #[serde(default)]
    pub value_columns: Vec<String>,
    /// Rows, as column → value.
    #[serde(default)]
    pub upserts: Vec<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub deletes: Vec<String>,
    #[serde(default)]
    pub run_id: Option<String>,
}

/// A foreign key: `column` holds the id of a row in `table` (same connector).
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordRelation {
    /// The foreign key column; for a key of several columns use `columns`.
    #[serde(default)]
    pub column: String,
    /// A multi-column foreign key, in the order of the target's key; the
    /// target row's id is their values joined with ":".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    pub table: String,
    /// The relation's name; default: the column without `_id` ("customer_id" → "customer").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<String>,
    /// The target's entity type; default: its table made singular.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_type: Option<String>,
}

fn default_id_column() -> String {
    "id".to_string()
}

/// Version of the graph shape records get (table entities, value entities, dates).
const RECORDS_SHAPE: u32 = 2;

/// The graph key of a synced table's own entity.
pub fn table_key(connector: &str, table: &str) -> String {
    format!("table {connector} {table}")
}

/// What a synced table holds, for its entity: columns, key, links, rows.
pub fn table_description(connector: &str, req: &RecordsRequest, rows: i64) -> String {
    let mut columns: Vec<String> = Vec::new();
    for row in &req.upserts {
        for column in row.keys() {
            if !column.starts_with('_') && !columns.contains(column) && columns.len() < 40 {
                columns.push(column.clone());
            }
        }
    }
    let mut text = format!("Table {} from {connector}: {rows} rows of {}.", req.table, singular(&req.table));
    if !columns.is_empty() {
        text.push_str(&format!(" Columns: {}.", columns.join(", ")));
    }
    if !req.id_column.starts_with('_') {
        text.push_str(&format!(" Key: {}.", req.id_column));
    }
    let links: Vec<String> = req.relations.iter().map(|r| format!("{} → {}", r.key_columns().join("+"), r.table)).collect();
    if !links.is_empty() {
        text.push_str(&format!(" Links: {}.", links.join(", ")));
    }
    text
}

const NAME_COLUMNS: &[&str] = &["name", "title", "full_name", "display_name", "label", "subject", "summary"];
const MAX_ATTRIBUTES: usize = 60;

/// "customers" → "customer", "companies" → "company".
pub fn singular(table: &str) -> String {
    let t = table.trim();
    if let Some(stem) = t.strip_suffix("ies").filter(|s| !s.is_empty()) {
        format!("{stem}y")
    } else if t.ends_with("ss") || t.ends_with("us") {
        t.to_string()
    } else if let Some(stem) = t.strip_suffix('s').filter(|s| !s.is_empty()) {
        stem.to_string()
    } else {
        t.to_string()
    }
}

/// A value as text: strings as they are, other scalars printed, lists and
/// objects as compact JSON; None for null and empty.
fn value_text(value: &Value) -> Option<String> {
    let text = match value {
        Value::Null => return None,
        Value::String(s) => s.trim().to_string(),
        Value::Bool(_) | Value::Number(_) => value.to_string(),
        other => other.to_string(),
    };
    (!text.is_empty()).then(|| crate::agent::tools::trim_text(&text, 300))
}

/// The ledger key and graph key of a row.
pub fn record_key(connector: &str, table: &str, id: &str) -> String {
    format!("record {connector} {table} {}", &sha256_hex(id)[..16])
}

impl RecordRelation {
    /// Its columns, one or several.
    pub fn key_columns(&self) -> Vec<String> {
        if self.columns.is_empty() {
            vec![self.column.clone()].into_iter().filter(|c| !c.trim().is_empty()).collect()
        } else {
            self.columns.clone()
        }
    }

    /// The id of the row it points at: the columns' values joined with ":"
    /// (none when any is empty).
    pub fn target_id(&self, row: &serde_json::Map<String, Value>) -> Option<String> {
        let columns = self.key_columns();
        if columns.is_empty() {
            return None;
        }
        let parts: Option<Vec<String>> = columns.iter().map(|c| row.get(c).and_then(value_text)).collect();
        parts.map(|p| p.join(":"))
    }
}

fn relation_predicate(rel: &RecordRelation) -> String {
    match rel.predicate.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => p.to_string(),
        None if rel.columns.len() > 1 => singular(&rel.table),
        None => {
            let c = rel.column.trim();
            let stem = c.strip_suffix("_id").or_else(|| c.strip_suffix("Id")).unwrap_or(c);
            if stem.is_empty() { c.to_string() } else { stem.to_string() }
        }
    }
}

/// A row as the document the ledger keeps and the facts the graph gets.
pub fn record_row(connector: &str, req: &RecordsRequest, row: &serde_json::Map<String, Value>) -> Result<(SyncDocument, crate::commands::knowledge_graph::RecordGraph), String> {
    use crate::commands::knowledge_graph::{RecordGraph, RecordLink, RecordValue};
    let id = row.get(&req.id_column).and_then(value_text).ok_or_else(|| format!("column {} (the id) is missing", req.id_column))?;
    let entity_type = req.entity_type.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).unwrap_or_else(|| singular(&req.table));
    let name_column = match req.name_column.as_deref().filter(|c| !c.trim().is_empty()) {
        Some(c) => Some(c.to_string()),
        None => NAME_COLUMNS.iter().find(|c| row.get(**c).and_then(value_text).is_some()).map(|c| c.to_string()),
    };
    let name = name_column.as_deref().and_then(|c| row.get(c)).and_then(value_text).unwrap_or_else(|| format!("{entity_type} {id}"));
    let skip = |column: &str| {
        column == req.id_column
            || Some(column) == name_column.as_deref()
            || column.starts_with('_')
            || req.relations.iter().any(|r| r.key_columns().iter().any(|c| c == column))
            || req.value_columns.iter().any(|c| c == column)
    };
    let values: Vec<RecordValue> = req
        .value_columns
        .iter()
        .filter_map(|column| {
            let value = row.get(column).and_then(value_text)?;
            Some(RecordValue { column: column.clone(), value, entity_type: singular(column) })
        })
        .collect();
    let attributes: Vec<(String, String)> = row
        .iter()
        .filter(|(column, _)| !skip(column))
        .filter_map(|(column, value)| value_text(value).map(|v| (column.clone(), v)))
        .take(MAX_ATTRIBUTES)
        .collect();
    let relations: Vec<RecordLink> = req
        .relations
        .iter()
        .filter_map(|rel| {
            let target = rel.target_id(row)?;
            let target_type = rel.entity_type.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| singular(&rel.table));
            Some(RecordLink {
                predicate: relation_predicate(rel),
                key: record_key(connector, &rel.table, &target),
                placeholder: format!("{target_type} {target}"),
                entity_type: target_type,
            })
        })
        .collect();
    let mut content = format!("{} record `{}` in {connector} / {}.\n\n", capitalised(&entity_type), id, req.table);
    for (column, value) in &attributes {
        content.push_str(&format!("- **{column}**: {value}\n"));
    }
    for v in &values {
        content.push_str(&format!("- **{}**: {}\n", v.column, v.value));
    }
    for link in &relations {
        content.push_str(&format!("- **{}**: {}\n", link.predicate, link.placeholder));
    }
    let doc = SyncDocument {
        id: id.clone(),
        title: name.clone(),
        content,
        url: row.get("url").or_else(|| row.get("html_url")).and_then(value_text).filter(|u| u.starts_with("http")),
        updated_at: ["updated_at", "updatedAt", "modified_at"].iter().find_map(|c| row.get(*c).and_then(value_text)),
        folder: None,
        // In the hash: a changed mapping rewrites the row's facts.
        // `v`: the graph's shape for rows; a new shape rewrites every row once.
        metadata: Some(serde_json::json!({ "v": RECORDS_SHAPE, "entityType": entity_type, "relations": req.relations, "valueColumns": req.value_columns })),
        mode: Some("records".to_string()),
    };
    let graph = RecordGraph {
        key: record_key(connector, &req.table, &id),
        name,
        entity_type: entity_type.clone(),
        description: format!("{} record {id} in {connector}/{}", capitalised(&entity_type), req.table),
        listed_in: format!("{connector}/{}", req.table),
        table_key: table_key(connector, &req.table),
        table_description: String::new(),
        attributes,
        relations,
        values,
    };
    Ok((doc, graph))
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
}

/// Records added or changed and the graph counts they produced.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordsOutcome {
    #[serde(flatten)]
    pub sync: SyncOutcome,
    pub facts: usize,
}

/// Apply a batch of rows: the ledger and files as for documents, then each
/// written row's graph facts. Written files are still queued (ingest only
/// indexes a record's passages); deleted ones go to the delete cascade,
/// which removes their facts.
pub async fn sync_records(project_path: &str, connector: &str, req: &RecordsRequest) -> Result<RecordsOutcome, String> {
    if req.id_column.trim().is_empty() {
        return Err("idColumn must be a column name".to_string());
    }
    for rel in &req.relations {
        if !valid_name(&rel.table) {
            return Err(format!("relation table must be lowercase letters, digits, _ or - (got {:?})", rel.table));
        }
        if rel.key_columns().is_empty() {
            return Err(format!("a relation to {} needs column or columns", rel.table));
        }
    }
    let mut graphs = std::collections::HashMap::new();
    let mut docs = Vec::new();
    let mut failed = Vec::new();
    for row in &req.upserts {
        match record_row(connector, req, row) {
            Ok((doc, graph)) => {
                graphs.insert(doc.id.clone(), graph);
                docs.push(doc);
            }
            Err(error) => failed.push(SyncItemResult { id: String::new(), status: "error".into(), path: None, error: Some(error) }),
        }
    }
    let batch = SyncRequest { table: req.table.clone(), upserts: docs, deletes: req.deletes.clone(), run_id: req.run_id.clone() };
    let mut sync = sync_documents(project_path, connector, &batch).await?;
    // The rows as they are, for counts and sums (records_query).
    let raw: Vec<(String, &serde_json::Map<String, Value>)> = req
        .upserts
        .iter()
        .filter_map(|row| row.get(&req.id_column).and_then(value_text).map(|id| (id, row)))
        .collect();
    if let Err(err) = crate::commands::records_query::store_rows(project_path, connector, &req.table, &raw).await {
        eprintln!("[records] keeping rows for queries failed: {err}");
    }
    let rows = known_rows(project_path, connector, &req.table).await.unwrap_or(0);
    let description = table_description(connector, req, rows);
    let mut facts = 0;
    for result in sync.results.iter_mut().filter(|r| r.status == "added" || r.status == "updated") {
        let (Some(path), Some(graph)) = (result.path.clone(), graphs.get(&result.id)) else { continue };
        let graph = crate::commands::knowledge_graph::RecordGraph { table_description: description.clone(), ..graph.clone() };
        match crate::commands::knowledge_graph::store_record_graph(project_path, &path, &graph).await {
            Ok((_, n)) => facts += n,
            Err(err) => {
                result.status = "error".into();
                result.error = Some(format!("graph: {err}"));
            }
        }
    }
    sync.results.extend(failed);
    // The table's description follows its row count even when no row changed.
    if let Err(err) = crate::commands::knowledge_graph::describe_record_entity(project_path, &table_key(connector, &req.table), &description).await {
        eprintln!("[records] table description failed: {err}");
    }
    Ok(RecordsOutcome { sync, facts })
}

/// Rows of a table the ledger holds (not deleted).
async fn known_rows(project_path: &str, connector: &str, table: &str) -> Result<i64, String> {
    let client = active_client().await?;
    let key = project_key(project_path);
    client
        .query_one(
            "SELECT count(*) FROM llmwiki_source_sync WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND deleted_at IS NULL",
            &[&key, &connector, &table],
        )
        .await
        .map(|r| r.get(0))
        .map_err(|err| format!("row count: {err}"))
}

/// An upstream timestamp Postgres can store (RFC 3339 after normalising), or none.
fn parsed_time(value: Option<&str>) -> Option<String> {
    crate::commands::memory::parse_when(value?).map(|t| t.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(id: &str, title: &str, content: &str) -> SyncDocument {
        SyncDocument { id: id.into(), title: title.into(), content: content.into(), ..Default::default() }
    }

    #[test]
    fn names_paths_and_files_are_stable_and_safe() {
        assert!(valid_name("notion") && valid_name("google-drive") && valid_name("pages_v2"));
        assert!(!valid_name("") && !valid_name("Notion") && !valid_name("../x") && !valid_name("a/b"));
        let mut d = doc("page-1", "Onboarding: Day One!", "Laptops ship on day one.");
        let path = record_path("notion", "pages", &d);
        assert!(path.starts_with("raw/sources/notion/pages/onboarding-day-one-"), "{path}");
        assert!(path.ends_with(".md"));
        d.folder = Some("HR/../Policies".into());
        let nested = record_path("notion", "pages", &d);
        assert!(nested.starts_with("raw/sources/notion/pages/hr/policies/"), "no parent escapes: {nested}");
        assert_eq!(record_path("notion", "pages", &doc("x", "", "t")), format!("raw/sources/notion/pages/{}.md", &sha256_hex("x")[..10]));
        let file = render_record("notion", "pages", &SyncDocument { url: Some("https://n.so/p1".into()), ..doc("page-1", "Onboarding", "Laptops ship on day one.") });
        assert!(file.starts_with("---\ntitle: \"Onboarding\"\nsource_connector: notion\nsource_table: pages\nexternal_id: \"page-1\"\nurl: \"https://n.so/p1\"\n---\n\n# Onboarding\n\nLaptops ship"), "{file}");
    }

    #[test]
    fn content_hash_ignores_timestamps_but_not_text() {
        let a = doc("1", "T", "body");
        let b = SyncDocument { updated_at: Some("2026-12-03".into()), ..a.clone() };
        assert_eq!(content_hash(&a), content_hash(&b), "a moved timestamp is not a change");
        assert_ne!(content_hash(&a), content_hash(&doc("1", "T", "body changed")));
        assert_ne!(content_hash(&a), content_hash(&SyncDocument { metadata: Some(serde_json::json!({"owner": "hr"})), ..a.clone() }));
    }

    #[test]
    fn requests_and_records_are_checked() {
        let ok = SyncRequest { table: "pages".into(), ..Default::default() };
        assert!(check_request("notion", &ok).is_ok());
        assert!(check_request("Notion!", &ok).is_err());
        assert!(check_request("notion", &SyncRequest { table: "x y".into(), ..Default::default() }).is_err());
        let big = SyncRequest { table: "pages".into(), deletes: vec!["a".into(); MAX_BATCH + 1], ..Default::default() };
        assert!(check_request("notion", &big).is_err());
        assert!(check_record(&doc("", "t", "c")).is_err());
        assert!(check_record(&doc("1", "", "")).is_err());
        assert!(check_record(&doc("1", "", "only text")).is_ok());
        let parsed: SyncRequest = serde_json::from_str(r#"{"upserts":[{"id":"1","text":"from text","updatedAt":"2026-11-01 00:00:00+00:00"}]}"#).unwrap();
        assert_eq!((parsed.table.as_str(), parsed.upserts[0].content.as_str()), ("items", "from text"));
        assert!(parsed_time(parsed.upserts[0].updated_at.as_deref()).is_some(), "dlt's space-separated time is read too");
        assert!(parsed_time(Some("not a time")).is_none());
        assert!(parsed_time(Some("2026-11-01T00:00:00+00:00")).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn sync_is_idempotent_and_forgets_deleted_records() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let dir = std::env::temp_dir().join(format!("llm-wiki-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().to_string();
        let batch = |upserts: Vec<SyncDocument>, deletes: Vec<&str>| SyncRequest {
            table: "pages".into(),
            upserts,
            deletes: deletes.into_iter().map(String::from).collect(),
            run_id: None,
        };
        let first = sync_documents(&project, "notion", &batch(vec![doc("a", "Onboarding", "Day one."), doc("b", "Expenses", "30 days.")], vec![])).await.unwrap();
        assert_eq!(first.results.iter().map(|r| r.status.as_str()).collect::<Vec<_>>(), vec!["added", "added"]);
        assert_eq!(first.ingest.len(), 2);
        let path_b = first.results[1].path.clone().unwrap();
        assert!(dir.join(&path_b).exists());

        let again = sync_documents(&project, "notion", &batch(vec![doc("a", "Onboarding", "Day one."), doc("b", "Expenses", "30 days.")], vec![])).await.unwrap();
        assert!(again.results.iter().all(|r| r.status == "unchanged") && again.ingest.is_empty(), "a retried batch changes nothing");

        let renamed = sync_documents(&project, "notion", &batch(vec![doc("b", "Expense policy", "45 days.")], vec!["a", "zzz"])).await.unwrap();
        assert_eq!(renamed.results[0].status, "updated");
        assert_eq!(renamed.results[0].path.as_deref(), Some(path_b.as_str()), "the file never moves");
        assert!(std::fs::read_to_string(dir.join(&path_b)).unwrap().contains("45 days."));
        assert_eq!((renamed.results[1].status.as_str(), renamed.results[2].status.as_str()), ("deleted", "unknown"));
        assert_eq!(renamed.delete.len(), 1);
        assert!(!dir.join(first.results[0].path.as_ref().unwrap()).exists(), "deleted records leave disk at once");

        let back = sync_documents(&project, "notion", &batch(vec![doc("a", "Onboarding", "Day one.")], vec![])).await.unwrap();
        assert_eq!(back.results[0].status, "added", "a record deleted upstream can come back");
        let other = sync_documents(&project, "notion", &SyncRequest { table: "databases".into(), upserts: vec![doc("a", "Other", "x")], ..Default::default() }).await.unwrap();
        assert_eq!(other.results[0].status, "added", "ids are per table");

        // A full load that no longer contains "b" removes it; "a" (sent unchanged) stays.
        let run = |id: &str| Some(id.to_string());
        let full = SyncRequest { table: "pages".into(), upserts: vec![doc("a", "Onboarding", "Day one.")], deletes: vec![], run_id: run("r1") };
        assert_eq!(sync_documents(&project, "notion", &full).await.unwrap().results[0].status, "unchanged");
        let done = finish_snapshot(&project, "notion", &SnapshotFinish { table: "pages".into(), run_id: "r1".into(), allow_empty: false }).await.unwrap();
        assert_eq!(done.results.iter().map(|r| (r.id.as_str(), r.status.as_str())).collect::<Vec<_>>(), vec![("b", "deleted")]);
        assert_eq!(done.delete.len(), 1);
        let refused = finish_snapshot(&project, "notion", &SnapshotFinish { table: "pages".into(), run_id: "r-empty".into(), allow_empty: false }).await;
        assert!(refused.unwrap_err().contains("refusing"), "an empty run never wipes a table");
        let other_table = sync_documents(&project, "notion", &SyncRequest { table: "databases".into(), ..Default::default() }).await.unwrap();
        assert!(other_table.results.is_empty(), "other tables are untouched");
        std::fs::remove_dir_all(&dir).ok();
        set_active_config(None);
    }

    fn row(value: serde_json::Value) -> serde_json::Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn rows_become_entities_facts_and_relations() {
        assert_eq!(singular("customers"), "customer");
        assert_eq!(singular("companies"), "company");
        assert_eq!(singular("status"), "status");
        let req = RecordsRequest {
            table: "orders".into(),
            id_column: "id".into(),
            relations: vec![RecordRelation { column: "customer_id".into(), table: "customers".into(), ..Default::default() }],
            ..Default::default()
        };
        let (doc, graph) = record_row("crm", &req, &row(json!({"id": 17, "title": "Order 17", "amount": 1200.5, "paid": true, "note": null, "customer_id": "c1", "_dlt_id": "x"}))).unwrap();
        assert_eq!(doc.id, "17");
        assert_eq!(graph.name, "Order 17");
        assert_eq!(graph.entity_type, "order");
        assert_eq!(graph.attributes, vec![("amount".to_string(), "1200.5".to_string()), ("paid".to_string(), "true".to_string())]);
        assert_eq!(graph.relations.len(), 1);
        assert_eq!(graph.relations[0].predicate, "customer");
        assert_eq!(graph.relations[0].key, record_key("crm", "customers", "c1"));
        assert_eq!(graph.relations[0].placeholder, "customer c1");
        let file = render_record("crm", "orders", &doc);
        assert!(file.contains("source_mode: records\n"), "{file}");
        assert!(file.contains("- **amount**: 1200.5\n- **paid**: true\n- **customer**: customer c1\n"), "{file}");
        // No name column: "<type> <id>"; no id: an error.
        let (_, unnamed) = record_row("crm", &RecordsRequest { table: "customers".into(), id_column: "id".into(), ..Default::default() }, &row(json!({"id": "c9", "plan": "pro"}))).unwrap();
        assert_eq!(unnamed.name, "customer c9");
        assert!(record_row("crm", &req, &row(json!({"title": "x"}))).is_err());
        // A changed mapping is a changed record.
        let other = RecordsRequest { entity_type: Some("purchase".into()), ..req.clone() };
        let (doc2, _) = record_row("crm", &other, &row(json!({"id": 17, "title": "Order 17", "amount": 1200.5, "paid": true, "customer_id": "c1"}))).unwrap();
        assert_ne!(content_hash(&doc), content_hash(&doc2));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn records_become_graph_facts_against_postgres() {
        use crate::commands::source_index::{active_client, set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let dir = std::env::temp_dir().join(format!("llm-wiki-records-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().to_string();
        let key = project_key(&project);
        let client = active_client().await.unwrap();
        let facts = |predicate: &'static str| {
            let client = client.clone();
            let key = key.clone();
            async move {
                client
                    .query(
                        "SELECT s.name, coalesce(o.name, f.object_value) FROM llmwiki_kg_facts f JOIN llmwiki_kg_entities s ON s.id = f.subject_id \
                         LEFT JOIN llmwiki_kg_entities o ON o.id = f.object_id WHERE f.project_key = $1 AND f.predicate = $2 AND f.invalid_at IS NULL ORDER BY 1, 2",
                        &[&key, &predicate],
                    )
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
                    .collect::<Vec<_>>()
            }
        };
        let orders = |rows: Vec<serde_json::Value>, deletes: Vec<&str>| RecordsRequest {
            table: "orders".into(),
            id_column: "id".into(),
            relations: vec![RecordRelation { column: "customer_id".into(), table: "customers".into(), predicate: Some("placed_by".into()), ..Default::default() }],
            upserts: rows.into_iter().map(row).collect(),
            deletes: deletes.into_iter().map(String::from).collect(),
            ..Default::default()
        };
        let customers = |rows: Vec<serde_json::Value>| RecordsRequest { table: "customers".into(), id_column: "id".into(), upserts: rows.into_iter().map(row).collect(), ..Default::default() };

        // An order before its customer: the relation points at a placeholder.
        let first = sync_records(&project, "crm", &orders(vec![json!({"id": 1, "title": "Order 1", "amount": 50, "customer_id": "c1"})], vec![])).await.unwrap();
        assert_eq!(first.sync.results[0].status, "added");
        assert!(first.facts >= 3, "{first:?}");
        assert_eq!(facts("placed_by").await, vec![("Order 1".to_string(), "customer c1".to_string())]);
        // The customer arrives: same entity, now named; two customers called the same stay apart.
        sync_records(&project, "crm", &customers(vec![json!({"id": "c1", "name": "Acme", "plan": "pro"}), json!({"id": "c2", "name": "Acme", "plan": "free"})])).await.unwrap();
        assert_eq!(facts("placed_by").await, vec![("Order 1".to_string(), "Acme".to_string())]);
        let statement: String = client
            .query_one("SELECT statement FROM llmwiki_kg_facts WHERE project_key = $1 AND predicate = 'placed_by'", &[&key])
            .await
            .unwrap()
            .get(0);
        assert_eq!(statement, "Order 1 — placed by: Acme", "the placeholder's name is replaced");
        let plans = facts("plan").await;
        assert_eq!(plans.len(), 2, "{plans:?}");
        assert!(plans.contains(&("Acme".to_string(), "pro".to_string())) && plans.iter().any(|(n, v)| n != "Acme" && v == "free"), "{plans:?}");
        // Unchanged rows do nothing; a changed value closes the old fact.
        let again = sync_records(&project, "crm", &customers(vec![json!({"id": "c1", "name": "Acme", "plan": "pro"})])).await.unwrap();
        assert_eq!(again.sync.results[0].status, "unchanged");
        sync_records(&project, "crm", &customers(vec![json!({"id": "c1", "name": "Acme", "plan": "enterprise"})])).await.unwrap();
        let plans = facts("plan").await;
        assert!(plans.contains(&("Acme".to_string(), "enterprise".to_string())) && !plans.contains(&("Acme".to_string(), "pro".to_string())), "{plans:?}");
        let path = first.sync.results[0].path.clone().unwrap();
        // A deleted row's facts go with the delete cascade (kg_remove_source).
        let gone = sync_records(&project, "crm", &orders(vec![], vec!["1"])).await.unwrap();
        assert_eq!(gone.sync.delete.len(), 1);
        assert!(facts("placed_by").await.is_empty(), "a deleted row's facts go with the delete itself");
        let _ = path;
        assert_eq!(facts("plan").await.len(), 2, "the customers are untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn records_link_tables_values_dates_and_composite_keys_against_postgres() {
        use crate::commands::source_index::{active_client, set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let dir = std::env::temp_dir().join(format!("llm-wiki-records2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().to_string();
        let key = project_key(&project);
        let client = active_client().await.unwrap();
        // A document already knows "Norway" as a place and "Mercury" as a planet.
        for (name, kind) in [("Norway", "place"), ("Mercury", "concept")] {
            client
                .execute(
                    "INSERT INTO llmwiki_kg_entities (project_key, canonical_key, name, entity_type, search_text) VALUES ($1, lower($2), $2, $3, $2)",
                    &[&key, &name, &kind],
                )
                .await
                .unwrap();
        }
        let customers = RecordsRequest {
            table: "customers".into(),
            id_column: "id".into(),
            value_columns: vec!["country".into()],
            upserts: vec![
                row(json!({"id": "c1", "name": "Mercury", "country": "Norway", "since": "2024-03-01"})),
                row(json!({"id": "c2", "name": "Halcyon", "country": "Norway", "since": "not a date"})),
            ],
            ..Default::default()
        };
        sync_records(&project, "crm", &customers).await.unwrap();
        let lines = RecordsRequest {
            table: "order_lines".into(),
            id_column: "_record_id".into(),
            upserts: vec![row(json!({"_record_id": "7:1", "order_id": 7, "line": 1, "sku": "A1"}))],
            ..Default::default()
        };
        sync_records(&project, "crm", &lines).await.unwrap();
        let shipments = RecordsRequest {
            table: "shipments".into(),
            id_column: "id".into(),
            relations: vec![RecordRelation { columns: vec!["order_id".into(), "line_no".into()], table: "order_lines".into(), ..Default::default() }],
            upserts: vec![row(json!({"id": "s1", "order_id": 7, "line_no": 1, "carrier": "DHL"}))],
            ..Default::default()
        };
        sync_records(&project, "crm", &shipments).await.unwrap();
        let fact = |subject: &'static str, predicate: &'static str| {
            let client = client.clone();
            let key = key.clone();
            async move {
                client
                    .query(
                        "SELECT coalesce(o.name, f.object_value), o.entity_type, f.valid_from FROM llmwiki_kg_facts f JOIN llmwiki_kg_entities s ON s.id = f.subject_id \
                         LEFT JOIN llmwiki_kg_entities o ON o.id = f.object_id WHERE f.project_key = $1 AND s.name = $2 AND f.predicate = $3 AND f.invalid_at IS NULL",
                        &[&key, &subject, &predicate],
                    )
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1), r.get::<_, Option<String>>(2)))
                    .collect::<Vec<_>>()
            }
        };
        // Both customers link to the one "Norway" entity the documents had (place ~ country).
        let norway: Vec<i64> = client
            .query("SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 AND canonical_key = 'norway'", &[&key])
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(norway.len(), 1);
        assert_eq!(fact("Halcyon", "country").await, vec![("Norway".to_string(), Some("place".to_string()), None)]);
        // A customer named "Mercury" does not join the planet: types differ.
        let mercuries: i64 = client.query_one("SELECT count(*) FROM llmwiki_kg_entities WHERE project_key = $1 AND name LIKE 'Mercury%'", &[&key]).await.unwrap().get(0);
        assert_eq!(mercuries, 2);
        // Dates date the fact; other text does not.
        assert_eq!(fact("Halcyon", "since").await[0].2, None);
        let dated = client
            .query_one(
                "SELECT f.valid_from FROM llmwiki_kg_facts f JOIN llmwiki_kg_entities s ON s.id = f.subject_id JOIN llmwiki_kg_records r ON r.entity_id = s.id \
                 WHERE f.project_key = $1 AND f.predicate = 'since' AND r.record_key = $2",
                &[&key, &record_key("crm", "customers", "c1")],
            )
            .await
            .unwrap()
            .get::<_, Option<String>>(0);
        assert_eq!(dated.as_deref(), Some("2024-03-01"));
        // Every row is listed in its table's entity, which describes the table.
        let tables = fact("Halcyon", "listed_in").await;
        assert_eq!(tables[0].0, "crm/customers table");
        assert_eq!(tables[0].1.as_deref(), Some("dataset_table"));
        let description: String = client
            .query_one("SELECT description FROM llmwiki_kg_entities WHERE project_key = $1 AND name = 'crm/customers table'", &[&key])
            .await
            .unwrap()
            .get(0);
        assert!(description.contains("2 rows") && description.contains("Columns: country, id, name, since"), "{description}");
        // A two-column foreign key finds its row.
        assert_eq!(fact("shipment s1", "order_line").await[0].0, "order_line 7:1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
