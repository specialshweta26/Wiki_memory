//! CSV sources as structured records (plans/reliable-knowledge-graph.md, gap 1).
//!
//! A CSV dropped into a project's sources is a table, not prose: instead of
//! LLM ingest, its rows go through records mode (`source_sync::sync_records`)
//! under the `csv` connector. Each row becomes a graph entity with its cells
//! as facts, no LLM. Importing the file again is a full load: changed rows
//! are updated, unchanged ones skipped, rows no longer in the file removed.
//! Deleting the CSV removes its records.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::commands::source_index::{active_config, sha256_hex, source_rel_for};
use crate::commands::source_sync::{self, RecordsRequest, SnapshotFinish, MAX_BATCH};

pub const CSV_CONNECTOR: &str = "csv";
/// Larger tables belong in a dlt pipeline (each row is a file and a passage).
pub const MAX_ROWS: usize = 5_000;
/// Synthetic key when no column identifies rows; `_` columns are not facts.
const ROW_COLUMN: &str = "_row";

#[derive(Debug, Clone, PartialEq)]
pub struct CsvTable {
    pub table: String,
    pub entity_type: String,
    pub id_column: String,
    pub rows: Vec<Map<String, Value>>,
    /// Columns whose few repeated values are things of their own (team,
    /// city, status): each value becomes one shared entity.
    pub value_columns: Vec<String>,
}

/// Columns of repeated, short, non-numeric, non-date text: at least 4 rows,
/// at most a third as many distinct values as rows (and at most 50).
pub fn value_columns(headers: &[String], rows: &[Map<String, Value>], skip: &[&str]) -> Vec<String> {
    if rows.len() < 4 {
        return Vec::new();
    }
    let name_like = |h: &str| ["name", "title", "full_name", "display_name", "label", "subject", "summary", "description", "notes", "note", "email", "url"].contains(&h.to_lowercase().as_str());
    headers
        .iter()
        .filter(|h| !skip.contains(&h.as_str()) && !h.starts_with('_') && !name_like(h))
        .filter(|h| {
            let values: Vec<&str> = rows.iter().filter_map(|r| r.get(*h).and_then(Value::as_str)).filter(|v| !v.trim().is_empty()).collect();
            if values.len() < 4 {
                return false;
            }
            let distinct: std::collections::HashSet<String> = values.iter().map(|v| v.trim().to_lowercase()).collect();
            let numeric = values.iter().all(|v| v.trim().replace([',', '%', '$'], "").parse::<f64>().is_ok());
            let dated = values.iter().all(|v| crate::commands::knowledge_graph::cell_date(v).is_some());
            let short = values.iter().all(|v| v.chars().count() <= 40);
            !numeric && !dated && short && distinct.len() >= 1 && distinct.len() <= 50 && distinct.len() * 3 <= values.len()
        })
        .cloned()
        .collect()
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CsvImport {
    pub table: String,
    pub rows: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub deleted: usize,
    pub errors: usize,
    pub facts: usize,
    /// Project-relative row files written (their passages still need indexing).
    pub written: Vec<String>,
    /// Why the file was not imported as records (ingest it as a document instead).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// The delimiter the first lines agree on: `,` `;` tab `|`, the first that
/// gives every line the same number (more than one) of fields; else `,`.
pub fn sniff_delimiter(text: &str) -> u8 {
    let sample = text.lines().filter(|l| !l.trim().is_empty()).take(20).collect::<Vec<_>>().join("\n");
    for delimiter in [b',', b';', b'\t', b'|'] {
        let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).has_headers(false).flexible(true).from_reader(sample.as_bytes());
        let counts: Vec<usize> = reader.records().filter_map(Result::ok).map(|r| r.len()).collect();
        if !counts.is_empty() && counts[0] > 1 && counts.iter().all(|c| *c == counts[0]) {
            return delimiter;
        }
    }
    b','
}

/// The table name for a CSV: its file name, plus a short hash of its path so
/// two `data.csv` in different folders stay apart.
pub fn table_for(rel: &str) -> (String, String) {
    let stem = std::path::Path::new(rel).file_stem().and_then(|s| s.to_str()).unwrap_or("table");
    let base: String = source_sync::slug(stem, 40).chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '_' }).collect();
    let base = base.trim_matches('_').to_string();
    let base = if base.is_empty() { "table".to_string() } else { base };
    let entity_type = source_sync::singular(&base);
    (format!("{base}-{}", &sha256_hex(rel)[..6]), entity_type)
}

/// Rows of a CSV with a header line. Columns named twice get `_2`, `_3`; the
/// key is an `id` column, else the first column when its values are unique,
/// else the row number.
pub fn parse_csv(rel: &str, text: &str) -> Result<CsvTable, String> {
    let text = text.trim_start_matches('\u{feff}');
    let delimiter = sniff_delimiter(text);
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).flexible(true).trim(csv::Trim::All).from_reader(text.as_bytes());
    let mut headers: Vec<String> = Vec::new();
    for (i, raw) in reader.headers().map_err(|e| format!("header: {e}"))?.iter().enumerate() {
        let base = if raw.trim().is_empty() { format!("column_{}", i + 1) } else { raw.trim().to_string() };
        let mut name = base.clone();
        let mut n = 2;
        while headers.contains(&name) {
            name = format!("{base}_{n}");
            n += 1;
        }
        headers.push(name);
    }
    if headers.len() < 2 {
        return Err("needs a header and at least two columns".to_string());
    }
    let mut rows = Vec::new();
    for (i, record) in reader.records().enumerate() {
        let record = record.map_err(|e| format!("row {}: {e}", i + 2))?;
        if record.iter().all(|v| v.trim().is_empty()) {
            continue;
        }
        if rows.len() >= MAX_ROWS {
            return Err(format!("more than {MAX_ROWS} rows; sync large tables with a dlt pipeline (mode=\"records\")"));
        }
        let mut row = Map::new();
        for (column, value) in headers.iter().zip(record.iter()) {
            row.insert(column.clone(), if value.is_empty() { Value::Null } else { Value::String(value.to_string()) });
        }
        row.insert(ROW_COLUMN.to_string(), Value::String((rows.len() + 1).to_string()));
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("has no rows".to_string());
    }
    let unique = |column: &str| {
        let mut seen = std::collections::HashSet::new();
        rows.iter().all(|r| matches!(r.get(column), Some(Value::String(v)) if seen.insert(v.clone())))
    };
    let id_column = headers
        .iter()
        .find(|h| h.eq_ignore_ascii_case("id") && unique(h))
        .or_else(|| headers.first().filter(|h| unique(h)))
        .cloned()
        .unwrap_or_else(|| ROW_COLUMN.to_string());
    if id_column != ROW_COLUMN {
        for row in &mut rows {
            row.remove(ROW_COLUMN);
        }
    }
    let (table, entity_type) = table_for(rel);
    let value_columns = value_columns(&headers, &rows, &[id_column.as_str()]);
    Ok(CsvTable { table, entity_type, id_column, rows, value_columns })
}

/// Import (or re-import) a CSV source as records. `skipped` says why a file
/// was left to normal ingest (no source index, no header, too many rows).
pub async fn import_csv(project_path: &str, source_path: &str) -> Result<CsvImport, String> {
    let rel = source_rel_for(project_path, source_path)?;
    let skip = |why: String| Ok(CsvImport { skipped: Some(why), ..Default::default() });
    if active_config().is_none() {
        return skip("structured records need the source index (Postgres)".to_string());
    }
    let text = match std::fs::read(std::path::Path::new(project_path).join(&rel)) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => return Err(format!("{rel}: {err}")),
    };
    let table = match parse_csv(&rel, &text) {
        Ok(table) => table,
        Err(why) => return skip(format!("{rel} {why}")),
    };
    let run_id = format!("csv-{}", uuid::Uuid::new_v4());
    let mut out = CsvImport { table: table.table.clone(), rows: table.rows.len(), ..Default::default() };
    for chunk in table.rows.chunks(MAX_BATCH) {
        let req = RecordsRequest {
            table: table.table.clone(),
            entity_type: Some(table.entity_type.clone()),
            id_column: table.id_column.clone(),
            value_columns: table.value_columns.clone(),
            upserts: chunk.to_vec(),
            run_id: Some(run_id.clone()),
            ..Default::default()
        };
        let result = source_sync::sync_records(project_path, CSV_CONNECTOR, &req).await?;
        out.facts += result.facts;
        for r in &result.sync.results {
            match r.status.as_str() {
                "added" => out.added += 1,
                "updated" => out.updated += 1,
                "unchanged" => out.unchanged += 1,
                _ => out.errors += 1,
            }
        }
        out.written.extend(result.sync.ingest.into_iter().map(|q| q.path));
    }
    // Rows gone from the file since the last import.
    let gone = source_sync::finish_snapshot(project_path, CSV_CONNECTOR, &SnapshotFinish { table: table.table.clone(), run_id, allow_empty: true }).await?;
    let paths: Vec<String> = gone.delete.into_iter().map(|q| q.path).collect();
    // (The ledger's delete already removed their passages and facts.)
    out.deleted = paths.len();
    Ok(out)
}

/// The CSV itself was deleted: remove all its records. Returns how many.
pub async fn remove_csv(project_path: &str, source_path: &str) -> Result<usize, String> {
    if active_config().is_none() {
        return Ok(0);
    }
    let rel = source_rel_for(project_path, source_path)?;
    let (table, _) = table_for(&rel);
    let run_id = format!("csv-removed-{}", uuid::Uuid::new_v4());
    let gone = source_sync::finish_snapshot(project_path, CSV_CONNECTOR, &SnapshotFinish { table, run_id, allow_empty: true }).await?;
    Ok(gone.delete.len())
}

#[tauri::command]
pub async fn records_import_csv(project_path: String, source_path: String) -> Result<CsvImport, String> {
    crate::panic_guard::run_guarded_async("records_import_csv", async move { import_csv(&project_path, &source_path).await }).await
}

#[tauri::command]
pub async fn records_remove_csv(project_path: String, source_path: String) -> Result<usize, String> {
    crate::panic_guard::run_guarded_async("records_remove_csv", async move { remove_csv(&project_path, &source_path).await }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_files_become_tables() {
        assert_eq!(sniff_delimiter("a;b;c\n1;2;3\n"), b';');
        assert_eq!(sniff_delimiter("a\tb\n1\t2\n"), b'\t');
        assert_eq!(sniff_delimiter("name,note\nx,\"a;b\"\n"), b',');
        let t = parse_csv("raw/sources/HR/Employees 2024.csv", "\u{feff}Name,Team,Name\nAsha,Data,A\nRavi,Ops,R\n\n").unwrap();
        assert!(t.table.starts_with("employees_2024-"), "{}", t.table);
        assert_eq!(t.entity_type, "employees_2024");
        assert_eq!(t.id_column, "Name", "first column, unique");
        assert_eq!(t.rows.len(), 2, "blank lines skipped");
        assert_eq!(t.rows[0].get("Name_2"), Some(&Value::String("A".into())), "repeated header renamed");
        assert!(t.rows[0].get("_row").is_none());
        let t = parse_csv("raw/sources/orders.csv", "status;amount\nopen;10\nopen;12\n").unwrap();
        assert_eq!((t.id_column.as_str(), t.entity_type.as_str()), ("_row", "order"), "no unique column: row number");
        assert_eq!(t.rows[1].get("_row"), Some(&Value::String("2".into())));
        let t = parse_csv("raw/sources/c.csv", "code,ID\nx,7\nx,8\n").unwrap();
        assert_eq!(t.id_column, "ID");
        assert!(parse_csv("raw/sources/one.csv", "only\n1\n").is_err());
        assert!(parse_csv("raw/sources/empty.csv", "a,b\n").is_err());
        assert_ne!(table_for("raw/sources/a/data.csv").0, table_for("raw/sources/b/data.csv").0);
        let t = parse_csv(
            "raw/sources/staff.csv",
            "id,name,team,city,salary,started,email\n1,Asha,Data,Pune,100,2024-01-02,a@x\n2,Ravi,Data,Oslo,120,2024-02-03,r@x\n3,Mei,Ops,Pune,90,2023-05-06,m@x\n4,Li,Data,Pune,95,2022-07-08,l@x\n5,Jo,Ops,Oslo,80,2021-01-01,j@x\n6,Al,Data,Pune,70,2020-01-01,al@x\n",
        )
        .unwrap();
        assert_eq!(t.value_columns, vec!["team".to_string(), "city".to_string()], "not names, numbers, dates or ids");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn csv_import_reimport_and_remove_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let dir = std::env::temp_dir().join(format!("llm-wiki-csv-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("raw/sources")).unwrap();
        let project = dir.to_string_lossy().to_string();
        let file = dir.join("raw/sources/customers.csv");
        std::fs::write(&file, "id,name,plan\nc1,Acme,pro\nc2,Globex,free\n").unwrap();
        let first = import_csv(&project, "raw/sources/customers.csv").await.unwrap();
        assert_eq!((first.rows, first.added, first.deleted), (2, 2, 0), "{first:?}");
        assert_eq!(first.written.len(), 2);
        assert!(first.facts >= 4);
        let again = import_csv(&project, "raw/sources/customers.csv").await.unwrap();
        assert_eq!((again.unchanged, again.added, again.updated), (2, 0, 0));
        std::fs::write(&file, "id,name,plan\nc1,Acme,enterprise\n").unwrap();
        let edited = import_csv(&project, "raw/sources/customers.csv").await.unwrap();
        assert_eq!((edited.updated, edited.deleted), (1, 1), "{edited:?}");
        assert_eq!(remove_csv(&project, "raw/sources/customers.csv").await.unwrap(), 1);
        let left = walkdir::WalkDir::new(dir.join("raw/sources/csv")).into_iter().flatten().filter(|e| e.file_type().is_file()).count();
        assert_eq!(left, 0, "row files removed with the CSV");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
