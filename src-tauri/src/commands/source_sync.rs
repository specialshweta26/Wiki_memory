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
fn slug(text: &str, max_chars: usize) -> String {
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
    client.batch_execute(SCHEMA_SQL).await.map_err(|err| format!("source sync schema: {err}"))?;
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

    for id in &req.deletes {
        let row = client
            .query_opt(
                "UPDATE llmwiki_source_sync SET deleted_at = now(), synced_at = now() \
                 WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND external_id = $4 AND deleted_at IS NULL RETURNING path",
                &[&key, &connector, &table, id],
            )
            .await
            .map_err(|err| format!("source sync delete: {err}"))?;
        match row {
            Some(row) => {
                let path: String = row.get(0);
                // Gone from disk at once; the cascade removes what was built from it.
                let _ = std::fs::remove_file(root.join(&path));
                outcome.delete.push(QueuedSource { path: path.clone(), folder_context: String::new() });
                outcome.results.push(SyncItemResult { id: id.clone(), status: "deleted".into(), path: Some(path), error: None });
            }
            None => outcome.results.push(SyncItemResult { id: id.clone(), status: "unknown".into(), path: None, error: None }),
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
    client.batch_execute(SCHEMA_SQL).await.map_err(|err| format!("source sync schema: {err}"))?;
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

/// An upstream timestamp Postgres can store (RFC 3339 after normalising), or none.
fn parsed_time(value: Option<&str>) -> Option<String> {
    crate::commands::memory::parse_when(value?).map(|t| t.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
