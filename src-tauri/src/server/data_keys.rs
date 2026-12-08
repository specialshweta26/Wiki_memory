//! Guessed keys (Data → Graph model): foreign keys a database does not
//! declare, as warehouses (Databricks, Snowflake, BigQuery) often don't.
//!
//! - **Names first, no model.** `customer_id` in an order table points at the
//!   table whose key is `customer_id`, or whose name is customer(s); prefixes
//!   and suffixes like `dim_`, `_mst`, `_hdr` are ignored. Types must agree.
//! - **Then, optionally, the model**, given the tables, columns, keys and
//!   business meaning. Its answer is grounded: both columns must exist.
//! - **A person decides.** Guesses are `suggested`; accepting one makes it a
//!   foreign key everywhere the catalog is read (marked `inferred`), so the
//!   graph model can use it and sync draws its edges. Rejected guesses are
//!   not suggested again. A rescan keeps all of it.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{json, Value};

use super::data_intel::{json_object, CatalogTable};
use crate::commands::source_index::{ensure_once, project_key, Db};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_di_keys (
    project_key  text        NOT NULL,
    connector    text        NOT NULL,
    table_name   text        NOT NULL,
    column_name  text        NOT NULL,
    ref_table    text        NOT NULL,
    ref_column   text        NOT NULL,
    source       text        NOT NULL,
    confidence   real        NOT NULL,
    reason       text        NOT NULL DEFAULT '',
    status       text        NOT NULL DEFAULT 'suggested',
    updated_by   text        NOT NULL DEFAULT '',
    updated_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, connector, table_name, column_name, ref_table)
);
"#;

async fn client() -> Result<Db, String> {
    let client = crate::commands::tenancy::schema_ready().await?;
    ensure_once(&client, "data_keys", SCHEMA_SQL).await.map_err(|e| format!("guessed keys schema failed: {e}"))?;
    Ok(client)
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

/// One guessed foreign key: `table.column` holds values of `ref_table.ref_column`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyGuess {
    pub connector: String,
    pub table: String,
    pub column: String,
    pub ref_table: String,
    pub ref_column: String,
    /// `names` or `ai`.
    pub source: String,
    pub confidence: f32,
    pub reason: String,
}

const PREFIXES: &[&str] = &["dim_", "fact_", "fct_", "stg_", "raw_", "tbl_", "ref_", "lkp_", "lookup_", "mst_", "master_", "src_", "d_", "f_", "t_"];
const SUFFIXES: &[&str] = &["_mst", "_master", "_dim", "_hdr", "_header", "_tbl", "_table", "_snap", "_snapshot", "_details", "_detail", "_dtl", "_lines", "_line", "_fact"];
const KEY_SUFFIXES: &[&str] = &["_id", "_key", "_code", "_no", "_num", "_sk", "id"];

fn columns(info: &Value) -> Vec<(String, String)> {
    info.get("columns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| Some((c.get("name")?.as_str()?.to_string(), c.get("type").and_then(Value::as_str).unwrap_or("").to_lowercase())))
        .collect()
}

fn primary_key(info: &Value) -> Vec<String> {
    info.get("primaryKey").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

fn declared(info: &Value) -> BTreeSet<String> {
    info.get("foreignKeys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|f| f.get("columns").and_then(Value::as_array).cloned().unwrap_or_default())
        .filter_map(|c| c.as_str().map(str::to_lowercase))
        .collect()
}

fn singular(word: &str) -> String {
    if word.len() > 4 && word.ends_with("ies") {
        format!("{}y", &word[..word.len() - 3])
    } else if word.ends_with("sses") || word.ends_with("xes") || word.ends_with("ches") || word.ends_with("shes") {
        word[..word.len() - 2].to_string()
    } else if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") && !word.ends_with("us") && !word.ends_with("is") {
        word[..word.len() - 1].to_string()
    } else {
        word.to_string()
    }
}

/// What a table is called without decoration: "dim_customers" → {"customers", "customer"}.
fn table_stems(table: &str) -> BTreeSet<String> {
    let mut name = table.rsplit('.').next().unwrap_or(table).to_lowercase();
    for p in PREFIXES {
        if let Some(rest) = name.strip_prefix(p) {
            if !rest.is_empty() {
                name = rest.to_string();
                break;
            }
        }
    }
    for s in SUFFIXES {
        if let Some(rest) = name.strip_suffix(s) {
            if !rest.is_empty() {
                name = rest.to_string();
                break;
            }
        }
    }
    let mut out = BTreeSet::from([name.clone(), singular(&name)]);
    if let Some(last) = name.rsplit('_').next() {
        if last != name && last.len() > 2 {
            out.insert(singular(last));
        }
    }
    out
}

/// "customer_id" → "customer"; "cust_key" → "cust"; "id" → "".
fn key_stem(column: &str) -> String {
    let c = column.to_lowercase();
    for s in KEY_SUFFIXES {
        if let Some(rest) = c.strip_suffix(s) {
            return rest.trim_end_matches('_').to_string();
        }
    }
    c
}

fn looks_like_key(column: &str) -> bool {
    let c = column.to_lowercase();
    KEY_SUFFIXES.iter().any(|s| c.ends_with(s) && c.len() > s.len())
}

fn type_family(t: &str) -> &'static str {
    if t.is_empty() {
        "?"
    } else if ["int", "serial", "number", "numeric", "decimal", "bigint", "long", "short"].iter().any(|k| t.contains(k)) {
        "number"
    } else if ["char", "text", "string", "uuid", "varchar"].iter().any(|k| t.contains(k)) {
        "text"
    } else {
        "other"
    }
}

fn types_agree(a: &str, b: &str) -> bool {
    let (x, y) = (type_family(a), type_family(b));
    x == "?" || y == "?" || x == y
}

/// The column a table's rows are found by: its declared single-column key,
/// else `id`, else a `<name>_id` (or `_key`, `_code`) column matching its name.
fn row_key(t: &CatalogTable) -> Option<(String, String)> {
    let cols = columns(&t.info);
    let find = |name: &str| cols.iter().find(|(c, _)| c.eq_ignore_ascii_case(name)).cloned();
    let pk = primary_key(&t.info);
    match pk.len() {
        1 => return find(&pk[0]),
        // Rows of a composite key aren't pointed at by one column.
        n if n > 1 => return None,
        _ => {}
    }
    if let Some(id) = find("id") {
        return Some(id);
    }
    let stems = table_stems(&t.table);
    cols.iter()
        .find(|(c, _)| looks_like_key(c) && {
            let k = key_stem(c);
            !k.is_empty() && (stems.contains(&k) || stems.iter().any(|s| s.starts_with(&k) && k.len() >= 3))
        })
        .cloned()
}

/// A dimension or master table: what facts point at.
fn is_dimension(table: &str) -> bool {
    let name = table.rsplit('.').next().unwrap_or(table).to_lowercase();
    ["dim_", "d_", "mst_", "master_", "ref_", "lkp_", "lookup_"].iter().any(|p| name.starts_with(p))
        || ["_dim", "_mst", "_master"].iter().any(|s| name.ends_with(s))
}

/// The last word of a table's name ("fact_return_orders" → "order"): a
/// weaker match than the whole name.
fn tail_stem(table: &str) -> Option<String> {
    let name = table.rsplit('.').next().unwrap_or(table).to_lowercase();
    let last = name.rsplit('_').next()?;
    (last != name && last.len() > 2).then(|| singular(last))
}

/// Foreign keys guessed from names and types alone, best target per column.
///
/// For a key-like column `c` (`…_id`, `_key`, `_code`…) of table T and
/// another table U of the same source:
/// - `c` is U's row key by name (`cust_id` ↔ `cust_mst.cust_id`): 0.85;
/// - `c` names U (`customer_id` ↔ `dim_customer`): 0.75, or 0.65 when it
///   names only U's last word (`order_id` ↔ `fact_return_orders`);
/// - U has the same column and U's name starts with what `c` names
///   (`return_id` ↔ `fact_return_orders.return_id`): 0.7;
/// - `c` is a role of U (`billing_address_id` ↔ `dim_address`): 0.6.
///
/// The referenced column is U's column of the same name, else `<name>_id`,
/// else U's row key. Types must agree where both are known.
/// A table's whole-name stems, without the weaker last-word one.
fn full_stems(table: &str) -> BTreeSet<String> {
    let stems = table_stems(table);
    let tail = tail_stem(table);
    if stems.len() <= 2 {
        return stems;
    }
    stems.into_iter().filter(|s| Some(s) != tail.as_ref()).collect()
}

/// The table a key's stem names best among `tables`: a whole-name match
/// (shortest table name first), else the shortest name starting with it
/// ("return" → fact_return_orders over fact_return_orderitems).
fn best_named<'a>(stem: &str, tables: &[&'a CatalogTable]) -> Option<&'a str> {
    if stem.len() < 3 {
        return None;
    }
    let exact = tables.iter().copied().filter(|t| full_stems(&t.table).contains(stem)).min_by_key(|t| t.table.len());
    let prefix = || {
        tables
            .iter()
            .filter_map(|t| full_stems(&t.table).into_iter().filter(|s| s.starts_with(&format!("{stem}_"))).map(|s| s.len()).min().map(|n| (n, *t)))
            .min_by_key(|(n, t)| (*n, t.table.len()))
            .map(|(_, t)| t)
    };
    exact.or_else(prefix).map(|t| t.table.as_str())
}

pub fn name_guesses(tables: &[CatalogTable]) -> Vec<KeyGuess> {
    let mut best: BTreeMap<(String, String, String), KeyGuess> = BTreeMap::new();
    for t in tables {
        let own_stems = full_stems(&t.table);
        let siblings: Vec<&CatalogTable> = tables.iter().filter(|u| u.connector == t.connector).collect();
        let own_key = row_key(t).map(|(c, _)| c.to_lowercase());
        let known = declared(&t.info);
        let pk = primary_key(&t.info);
        for (col, ty) in columns(&t.info) {
            let lower = col.to_lowercase();
            // A single-column key is the table's own; a part of a composite key may point elsewhere.
            if known.contains(&lower) || (own_key.as_deref() == Some(lower.as_str()) && pk.len() <= 1) || !looks_like_key(&col) {
                continue;
            }
            let stem = key_stem(&col);
            // `order_id` in the order table is its own identifier, not a pointer.
            if stem.is_empty() || best_named(&stem, &siblings) == Some(t.table.as_str()) {
                continue;
            }
            for u in tables {
                if u.connector != t.connector || u.table == t.table {
                    continue;
                }
                let u_cols = columns(&u.info);
                let find = |name: &str| u_cols.iter().find(|(c, _)| c.eq_ignore_ascii_case(name)).cloned();
                let key = row_key(u);
                let same = find(&col);
                let stems = table_stems(&u.table);
                let tail = tail_stem(&u.table);
                let whole = full_stems(&u.table);
                let ref_stem = key.as_ref().map(|(k, _)| key_stem(k)).unwrap_or_default();
                // A role names the whole target ("billing_address" → address), and not
                // the column's own table ("channel_order_id" in an order table).
                let role = whole
                    .iter()
                    .chain(std::iter::once(&ref_stem))
                    .find(|s| s.len() >= 4 && stem.ends_with(&format!("_{s}")) && !own_stems.contains(*s))
                    .cloned();
                let (confidence, reason, ref_col) = if key.as_ref().is_some_and(|(k, _)| k.eq_ignore_ascii_case(&col) && !k.eq_ignore_ascii_case("id")) {
                    (0.85, format!("same name as {}'s key", u.table), key.clone())
                } else if whole.contains(&stem) || (!ref_stem.is_empty() && ref_stem == stem) {
                    (0.75, format!("{col} names {}", u.table), same.clone().or_else(|| key.clone()))
                } else if tail.as_deref() == Some(stem.as_str()) {
                    (0.65, format!("{col} names {}", u.table), same.clone().or_else(|| key.clone()))
                } else if same.is_some() && stem.len() >= 3 && stems.iter().any(|s| s.starts_with(&format!("{stem}_"))) {
                    (0.7, format!("{} also has {col}", u.table), same.clone())
                } else if let Some(s) = role {
                    (0.6, format!("{col} is a kind of {}", u.table), same.clone().or_else(|| find(&format!("{s}_id"))).or_else(|| key.clone()))
                } else if same.is_some() && is_dimension(&u.table) && !is_dimension(&t.table) {
                    (0.6, format!("{} also has {col}", u.table), same.clone())
                } else {
                    continue;
                };
                let Some((mut ref_col, ref_ty)) = ref_col else { continue };
                let mut confidence = confidence;
                if !types_agree(&ty, &ref_ty) {
                    // A surrogate key of another type: the target's natural key for
                    // the same thing ("source_customer_id") may hold these values.
                    let natural = u_cols.iter().find(|(c, cty)| {
                        let k = key_stem(c);
                        looks_like_key(c) && (k == stem || k.ends_with(&format!("_{stem}"))) && !c.eq_ignore_ascii_case(&ref_col) && types_agree(&ty, cty)
                    });
                    let Some((c, _)) = natural else { continue };
                    ref_col = c.clone();
                    confidence -= 0.1;
                }
                let guess = KeyGuess {
                    connector: t.connector.clone(),
                    table: t.table.clone(),
                    column: col.clone(),
                    ref_table: u.table.clone(),
                    ref_column: ref_col,
                    source: "names".into(),
                    confidence,
                    reason,
                };
                let slot = (t.connector.clone(), t.table.clone(), col.clone());
                if best.get(&slot).is_none_or(|g| g.confidence < guess.confidence) {
                    best.insert(slot, guess);
                }
            }
        }
    }
    // Two guesses pointing opposite ways between the same columns: keep the
    // surer one (on a tie, the one pointing at the target's row key).
    let all: Vec<KeyGuess> = best.into_values().collect();
    let is_key = |table: &str, column: &str| {
        tables.iter().find(|t| t.table == table).and_then(row_key).is_some_and(|(k, _)| k.eq_ignore_ascii_case(column))
    };
    all.iter()
        .filter(|g| {
            !all.iter().any(|o| {
                o.connector == g.connector
                    && o.table == g.ref_table
                    && o.column.eq_ignore_ascii_case(&g.ref_column)
                    && o.ref_table == g.table
                    && o.ref_column.eq_ignore_ascii_case(&g.column)
                    && (o.confidence > g.confidence || (o.confidence == g.confidence && is_key(&o.ref_table, &o.ref_column) && !is_key(&g.ref_table, &g.ref_column)))
            })
        })
        .cloned()
        .collect()
}

const AI_SYSTEM: &str = "You are a data architect. The tables below come from one database whose foreign keys are not declared. \
Find columns that hold the key of a row in another table (foreign keys). Answer with JSON only: \
{\"keys\": [{\"from\": \"connector/table.column\", \"to\": \"connector/table.column\", \"confidence\": 0.0, \"reason\": \"short\"}]}. \
`to` is the referenced table's key column. Use only the tables and columns given; never invent names. \
Skip a table's own key, measures, dates and free text. Leave out guesses below 0.5 confidence.";

/// Room for the model's answer.
const AI_MAX_TOKENS: u32 = 8_000;
/// Tables sent to the model at most (the listing is names only).
const AI_MAX_TABLES: usize = 150;

fn ai_listing(tables: &[CatalogTable]) -> Value {
    json!({ "tables": tables.iter().take(AI_MAX_TABLES).map(|t| {
        json!({
            "table": format!("{}/{}", t.connector, t.table),
            "meaning": t.semantics.as_ref().and_then(|s| s.get("businessName")).cloned().unwrap_or(Value::Null),
            "key": primary_key(&t.info),
            "columns": columns(&t.info).into_iter().map(|(c, ty)| if ty.is_empty() { c } else { format!("{c}:{ty}") }).collect::<Vec<_>>(),
            "declaredForeignKeys": t.info.get("foreignKeys").cloned().unwrap_or(json!([])),
        })
    }).collect::<Vec<_>>() })
}

/// The model's guesses, kept only where both columns exist.
pub fn ground_ai(answer: &Value, tables: &[CatalogTable]) -> Vec<KeyGuess> {
    let split = |r: &str| -> Option<(String, String, String)> {
        let (table, column) = r.rsplit_once('.')?;
        let (connector, table) = table.split_once('/')?;
        Some((connector.to_string(), table.to_string(), column.to_string()))
    };
    let exists = |c: &str, t: &str, col: &str| tables.iter().any(|x| x.connector == c && x.table == t && columns(&x.info).iter().any(|(n, _)| n == col));
    answer
        .get("keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|k| {
            let (c, t, col) = split(k.get("from")?.as_str()?)?;
            let (rc, rt, rcol) = split(k.get("to")?.as_str()?)?;
            if c != rc || t == rt || !exists(&c, &t, &col) || !exists(&rc, &rt, &rcol) {
                return None;
            }
            let table = tables.iter().find(|x| x.connector == c && x.table == t)?;
            if declared(&table.info).contains(&col.to_lowercase()) {
                return None;
            }
            let confidence = k.get("confidence").and_then(Value::as_f64).unwrap_or(0.6).clamp(0.0, 1.0) as f32;
            (confidence >= 0.5).then(|| KeyGuess {
                connector: c,
                table: t,
                column: col,
                ref_table: rt,
                ref_column: rcol,
                source: "ai".into(),
                confidence,
                reason: k.get("reason").and_then(Value::as_str).unwrap_or("").chars().take(200).collect(),
            })
        })
        .collect()
}

/// Guess the keys of every scanned table and keep them as suggestions.
/// Accepted and rejected guesses stay as a person left them.
pub async fn infer(project_path: &str, llm: Option<&crate::agent::provider::LlmConfig>) -> Result<Value, String> {
    let tables = super::data_intel::catalog(project_path).await?;
    if tables.is_empty() {
        return Err("Scan a connector's schema first".into());
    }
    let mut guesses = name_guesses(&tables);
    let from_names = guesses.len();
    let mut from_ai = 0;
    if let Some(llm) = llm {
        let llm_client = crate::agent::provider::LlmClient::new(llm.clone())?.structured_task_config(AI_MAX_TOKENS);
        let raw = llm_client.generate_text(AI_SYSTEM, &ai_listing(&tables).to_string(), &[]).await?;
        let answer = json_object(&raw).ok_or("The model's answer was not JSON")?;
        for g in ground_ai(&answer, &tables) {
            from_ai += 1;
            match guesses.iter_mut().find(|x| x.connector == g.connector && x.table == g.table && x.column == g.column && x.ref_table == g.ref_table) {
                // Both agree: more sure, and the reasons together.
                Some(x) => {
                    x.confidence = (x.confidence.max(g.confidence) + 0.1).min(0.97);
                    x.source = "names+ai".into();
                    if !g.reason.is_empty() {
                        x.reason = format!("{}; {}", x.reason, g.reason);
                    }
                }
                None => guesses.push(g),
            }
        }
    }
    let key = project_key(project_path);
    let client = client().await?;
    // Fresh guesses replace pending ones the same way made (a names-only run
    // keeps the model's); accepted and rejected stay as decided.
    let stale = if llm.is_some() { "status = 'suggested'" } else { "status = 'suggested' AND source = 'names'" };
    client
        .execute(format!("DELETE FROM llmwiki_di_keys WHERE project_key = $1 AND {stale}").as_str(), &[&key])
        .await
        .map_err(|e| db("clear old guesses", e))?;
    for g in &guesses {
        client
            .execute(
                "INSERT INTO llmwiki_di_keys (project_key, connector, table_name, column_name, ref_table, ref_column, source, confidence, reason) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) \
                 ON CONFLICT (project_key, connector, table_name, column_name, ref_table) DO UPDATE SET \
                   ref_column = EXCLUDED.ref_column, source = EXCLUDED.source, confidence = EXCLUDED.confidence, reason = EXCLUDED.reason, updated_at = now() \
                 WHERE llmwiki_di_keys.status = 'suggested'",
                &[&key, &g.connector, &g.table, &g.column, &g.ref_table, &g.ref_column, &g.source, &g.confidence, &g.reason],
            )
            .await
            .map_err(|e| db("save guessed key", e))?;
    }
    Ok(json!({ "suggested": guesses.len(), "fromNames": from_names, "fromAi": from_ai }))
}

/// Every guessed key of the project, newest status first.
pub async fn list(project_path: &str) -> Result<Vec<Value>, String> {
    let rows = client()
        .await?
        .query(
            "SELECT connector, table_name, column_name, ref_table, ref_column, source, confidence, reason, status \
             FROM llmwiki_di_keys WHERE project_key = $1 ORDER BY status = 'suggested' DESC, confidence DESC, table_name, column_name",
            &[&project_key(project_path)],
        )
        .await
        .map_err(|e| db("read guessed keys", e))?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "connector": r.get::<_, String>(0), "table": r.get::<_, String>(1), "column": r.get::<_, String>(2),
                "refTable": r.get::<_, String>(3), "refColumn": r.get::<_, String>(4), "source": r.get::<_, String>(5),
                "confidence": r.get::<_, f32>(6), "reason": r.get::<_, String>(7), "status": r.get::<_, String>(8),
            })
        })
        .collect())
}

/// Accept or reject a guess (or put it back to `suggested`).
pub async fn review(project_path: &str, user: &str, connector: &str, table: &str, column: &str, ref_table: &str, status: &str) -> Result<bool, String> {
    if !["accepted", "rejected", "suggested"].contains(&status) {
        return Err(format!("Unknown status: {status}"));
    }
    let n = client()
        .await?
        .execute(
            "UPDATE llmwiki_di_keys SET status = $6, updated_by = $7, updated_at = now() \
             WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND column_name = $4 AND ref_table = $5",
            &[&project_key(project_path), &connector, &table, &column, &ref_table, &status, &user],
        )
        .await
        .map_err(|e| db("review guessed key", e))?;
    Ok(n > 0)
}

/// Accepted guesses as foreign keys of their tables (`inferred: true`), so
/// everything reading the catalog sees them like declared ones.
pub async fn merge_accepted(key: &str, tables: &mut [CatalogTable]) -> Result<(), String> {
    let rows = client()
        .await?
        .query(
            "SELECT connector, table_name, column_name, ref_table, ref_column FROM llmwiki_di_keys WHERE project_key = $1 AND status = 'accepted'",
            &[&key],
        )
        .await
        .map_err(|e| db("read accepted keys", e))?;
    for r in &rows {
        let (connector, table, column, ref_table, ref_column): (String, String, String, String, String) = (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4));
        let Some(t) = tables.iter_mut().find(|t| t.connector == connector && t.table == table) else { continue };
        if declared(&t.info).contains(&column.to_lowercase()) {
            continue;
        }
        let Some(obj) = t.info.as_object_mut() else { continue };
        let fks = obj.entry("foreignKeys").or_insert_with(|| json!([]));
        if let Some(list) = fks.as_array_mut() {
            list.push(json!({ "columns": [column], "table": ref_table, "refColumns": [ref_column], "inferred": true }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str, columns: &[(&str, &str)], pk: &[&str], fks: Value) -> CatalogTable {
        CatalogTable {
            connector_id: "con_retail".into(),
            connector: "retail".into(),
            table: name.into(),
            info: json!({
                "columns": columns.iter().map(|(n, t)| json!({"name": n, "type": t})).collect::<Vec<_>>(),
                "primaryKey": pk,
                "foreignKeys": fks,
            }),
            ..Default::default()
        }
    }

    fn warehouse() -> Vec<CatalogTable> {
        vec![
            table("cust_mst", &[("cust_id", "bigint"), ("cust_nm", "string")], &[], json!([])),
            table("dim_address", &[("address_id", "bigint"), ("customer_id", "bigint"), ("city", "string")], &[], json!([])),
            table("ord_hdr", &[("ord_id", "bigint"), ("cust_id", "bigint"), ("billing_address_id", "bigint"), ("ord_dt", "date")], &["ord_id"], json!([])),
            table("ord_itm", &[("ord_id", "bigint"), ("prd_id", "string"), ("qty", "int")], &["ord_id", "prd_id"], json!([])),
            table("prd_mst", &[("prd_id", "string"), ("prd_nm", "string")], &[], json!([])),
            table("customers", &[("id", "bigint"), ("name", "string")], &[], json!([])),
        ]
    }

    #[test]
    fn stems_and_row_keys() {
        assert!(table_stems("dim_customers").contains("customer"));
        assert!(table_stems("gold.fact_sales_orders").contains("sales_order"));
        assert!(table_stems("cust_mst").contains("cust"));
        assert_eq!(key_stem("customer_id"), "customer");
        let w = warehouse();
        assert_eq!(row_key(&w[0]).unwrap().0, "cust_id", "a <name>_id column matching the table");
        assert_eq!(row_key(&w[2]).unwrap().0, "ord_id", "the declared key");
        assert_eq!(row_key(&w[5]).unwrap().0, "id");
    }

    #[test]
    fn guesses_keys_from_names_and_types() {
        let guesses = name_guesses(&warehouse());
        let find = |t: &str, c: &str| guesses.iter().find(|g| g.table == t && g.column == c).map(|g| (g.ref_table.as_str(), g.ref_column.as_str()));
        assert_eq!(find("ord_hdr", "cust_id"), Some(("cust_mst", "cust_id")), "same name as the key");
        assert_eq!(find("ord_itm", "ord_id"), Some(("ord_hdr", "ord_id")), "part of a composite key");
        assert_eq!(find("ord_itm", "prd_id"), Some(("prd_mst", "prd_id")));
        assert_eq!(find("dim_address", "customer_id"), Some(("customers", "id")), "customer_id names customers");
        assert_eq!(find("ord_hdr", "billing_address_id"), Some(("dim_address", "address_id")), "a role of address");
        assert_eq!(find("ord_hdr", "ord_id"), None, "a table's own key");
        assert_eq!(find("cust_mst", "cust_id"), None);
    }

    #[test]
    fn warehouse_facts_point_at_the_right_columns() {
        let w = vec![
            table("fact_orders", &[("source_order_id", "string"), ("order_id", "string"), ("channel_order_id", "string"), ("customer_id", "string")], &["source_order_id"], json!([])),
            table("fact_orderitems", &[("order_item_id", "string"), ("order_id", "string"), ("sub_order_id", "string")], &["order_item_id"], json!([])),
            table("fact_return_orders", &[("source_return_order_id", "string"), ("return_id", "string"), ("order_id", "string"), ("channel_order_id", "string")], &["source_return_order_id"], json!([])),
            table("fact_return_orderitems", &[("return_item_id", "string"), ("return_id", "string"), ("order_item_id", "string")], &["return_item_id"], json!([])),
            table("dim_customer", &[("customer_id", "string"), ("name", "string")], &[], json!([])),
        ];
        let guesses = name_guesses(&w);
        let find = |t: &str, c: &str| guesses.iter().find(|g| g.table == t && g.column == c).map(|g| (g.ref_table.as_str(), g.ref_column.as_str()));
        assert_eq!(find("fact_orderitems", "order_id"), Some(("fact_orders", "order_id")), "the same-named column, not the key, and orders over return orders");
        assert_eq!(find("fact_return_orders", "order_id"), Some(("fact_orders", "order_id")));
        assert_eq!(find("fact_return_orderitems", "return_id"), Some(("fact_return_orders", "return_id")));
        assert_eq!(find("fact_return_orderitems", "order_item_id"), Some(("fact_orderitems", "order_item_id")));
        assert_eq!(find("fact_orders", "customer_id"), Some(("dim_customer", "customer_id")));
        assert_eq!(find("fact_orderitems", "sub_order_id"), Some(("fact_orders", "order_id")), "a role of order");
        assert_eq!(find("fact_orders", "order_id"), None, "a table's own identifier");
        assert_eq!(find("fact_return_orders", "return_id"), None);
        assert_eq!(find("fact_orders", "channel_order_id"), None, "describes its own table");
        assert_eq!(find("fact_return_orders", "channel_order_id"), Some(("fact_orders", "channel_order_id")));
    }

    #[test]
    fn surrogate_keys_and_dimension_columns() {
        let w = vec![
            table("dim_customer", &[("customer_id", "BIGINT"), ("source_customer_id", "VARCHAR")], &[], json!([])),
            table("dim_product", &[("sku_code", "VARCHAR"), ("title", "VARCHAR")], &[], json!([])),
            table("fact_orders", &[("order_id", "VARCHAR"), ("customer_id", "VARCHAR"), ("sku_code", "VARCHAR")], &[], json!([])),
        ];
        let guesses = name_guesses(&w);
        let find = |t: &str, c: &str| guesses.iter().find(|g| g.table == t && g.column == c).map(|g| (g.ref_table.as_str(), g.ref_column.as_str()));
        assert_eq!(find("fact_orders", "customer_id"), Some(("dim_customer", "source_customer_id")), "the natural key of the same type");
        assert_eq!(find("fact_orders", "sku_code"), Some(("dim_product", "sku_code")), "a column shared with a dimension");
    }

    #[test]
    fn declared_keys_and_type_mismatches_are_skipped() {
        let mut w = warehouse();
        w[2].info["foreignKeys"] = json!([{ "columns": ["cust_id"], "table": "cust_mst" }]);
        w[4].info["columns"] = json!([{ "name": "prd_id", "type": "bigint" }]);
        let guesses = name_guesses(&w);
        assert!(!guesses.iter().any(|g| g.table == "ord_hdr" && g.column == "cust_id"), "declared already");
        assert!(!guesses.iter().any(|g| g.table == "ord_itm" && g.column == "prd_id"), "string vs bigint");
    }

    #[test]
    fn model_guesses_are_grounded() {
        let w = warehouse();
        let answer = json!({ "keys": [
            { "from": "retail/ord_hdr.cust_id", "to": "retail/cust_mst.cust_id", "confidence": 0.9, "reason": "orders belong to customers" },
            { "from": "retail/ord_hdr.store_id", "to": "retail/stores.id", "confidence": 0.9 },
            { "from": "retail/ord_hdr.ord_dt", "to": "retail/cust_mst.cust_id", "confidence": 0.3 },
            { "from": "other/ord_hdr.cust_id", "to": "retail/cust_mst.cust_id" },
        ]});
        let g = ground_ai(&answer, &w);
        assert_eq!(g.len(), 1);
        assert_eq!((g[0].table.as_str(), g[0].column.as_str(), g[0].ref_table.as_str(), g[0].source.as_str()), ("ord_hdr", "cust_id", "cust_mst", "ai"));
    }

    /// Scan → guess → accept: the catalog then lists the key as an inferred
    /// foreign key; a rejected guess is not suggested again.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn guessed_keys_round_trip_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = std::env::temp_dir().join(format!("llm-wiki-keys-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let scanned = vec![
            json!({ "name": "cust_mst", "columns": [{ "name": "cust_id", "type": "bigint" }, { "name": "cust_nm", "type": "string" }] }),
            json!({ "name": "ord_hdr", "columns": [{ "name": "ord_id", "type": "bigint" }, { "name": "cust_id", "type": "bigint" }, { "name": "prd_id", "type": "bigint" }], "primaryKey": ["ord_id"] }),
            json!({ "name": "prd_mst", "columns": [{ "name": "prd_id", "type": "bigint" }] }),
        ];
        super::super::data_intel::store_scan(&project, "con_test", "wh", &scanned).await.unwrap();
        let r = infer(&project, None).await.unwrap();
        assert_eq!(r["suggested"], 2, "{r}");
        assert!(review(&project, "asha", "wh", "ord_hdr", "cust_id", "cust_mst", "accepted").await.unwrap());
        assert!(review(&project, "asha", "wh", "ord_hdr", "prd_id", "prd_mst", "rejected").await.unwrap());
        assert!(review(&project, "asha", "wh", "ord_hdr", "prd_id", "prd_mst", "maybe").await.is_err());
        // Guessing again leaves both decisions alone.
        infer(&project, None).await.unwrap();
        let statuses: Vec<(String, String)> = list(&project).await.unwrap().iter().map(|k| (k["column"].as_str().unwrap().to_string(), k["status"].as_str().unwrap().to_string())).collect();
        assert!(statuses.contains(&("cust_id".into(), "accepted".into())) && statuses.contains(&("prd_id".into(), "rejected".into())), "{statuses:?}");
        let catalog = super::super::data_intel::catalog(&project).await.unwrap();
        let orders = catalog.iter().find(|t| t.table == "ord_hdr").unwrap();
        let fks = orders.info["foreignKeys"].as_array().unwrap();
        assert_eq!(fks.len(), 1);
        assert_eq!((fks[0]["table"].as_str(), fks[0]["inferred"].as_bool()), (Some("cust_mst"), Some(true)));
        let client = client().await.unwrap();
        let key = project_key(&project);
        client.execute("DELETE FROM llmwiki_di_keys WHERE project_key = $1", &[&key]).await.unwrap();
        client.execute("DELETE FROM llmwiki_di_tables WHERE project_key = $1", &[&key]).await.unwrap();
        client.execute("DELETE FROM llmwiki_di_changes WHERE project_key = $1", &[&key]).await.unwrap();
    }
}
