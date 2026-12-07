//! Counts, sums and filters over synced records (plans/reliable-knowledge-graph.md, gap 7).
//!
//! Graph and vector search are poor at "how many open orders", "total order
//! value per customer": they return a handful of similar passages, not every
//! row. Records mode (`source_sync::sync_records`) keeps each row as JSON
//! here, and `query` answers such questions with one parameterised SQL
//! statement — column names and values are parameters, never SQL text — so
//! an agent can count and add up exactly, citing the table it read.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::commands::source_index::{active_client, ensure_once, project_key};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_record_rows (
    project_key text        NOT NULL,
    connector   text        NOT NULL,
    table_name  text        NOT NULL,
    external_id text        NOT NULL,
    row         jsonb       NOT NULL,
    synced_at   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, connector, table_name, external_id)
);
CREATE INDEX IF NOT EXISTS llmwiki_record_rows_table ON llmwiki_record_rows (project_key, table_name);
"#;

pub const MAX_ROWS: i64 = 200;
const MAX_GROUPS: i64 = 100;

/// Keep rows as sent (columns starting with `_` dropped).
pub async fn store_rows(project_path: &str, connector: &str, table: &str, rows: &[(String, &Map<String, Value>)]) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let client = active_client().await?;
    ensure_once(&client, "records_query", SCHEMA_SQL).await.map_err(|e| format!("records schema: {e}"))?;
    let key = project_key(project_path);
    let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
    let docs: Vec<String> = rows
        .iter()
        .map(|(_, row)| Value::Object(row.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect()).to_string())
        .collect();
    client
        .execute(
            "INSERT INTO llmwiki_record_rows (project_key, connector, table_name, external_id, row, synced_at) \
             SELECT $1, $2, $3, id, doc::jsonb, now() FROM unnest($4::text[], $5::text[]) AS t(id, doc) \
             ON CONFLICT (project_key, connector, table_name, external_id) DO UPDATE SET row = EXCLUDED.row, synced_at = now()",
            &[&key, &connector, &table, &ids, &docs],
        )
        .await
        .map_err(|e| format!("records store: {e}"))?;
    Ok(())
}

/// A row deleted upstream.
pub async fn forget_row(project_path: &str, connector: &str, table: &str, id: &str) -> Result<(), String> {
    forget_rows(project_path, connector, table, &[id.to_string()]).await
}

pub async fn forget_rows(project_path: &str, connector: &str, table: &str, ids: &[String]) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    let client = active_client().await?;
    ensure_once(&client, "records_query", SCHEMA_SQL).await.map_err(|e| format!("records schema: {e}"))?;
    client
        .execute(
            "DELETE FROM llmwiki_record_rows WHERE project_key = $1 AND connector = $2 AND table_name = $3 AND external_id = ANY($4)",
            &[&project_key(project_path), &connector, &table, &ids],
        )
        .await
        .map_err(|e| format!("records forget: {e}"))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordTable {
    pub connector: String,
    pub table: String,
    pub rows: i64,
    pub columns: Vec<String>,
}

/// The tables a project holds, with their columns (from a sample of rows).
pub async fn list_tables(project_path: &str) -> Result<Vec<RecordTable>, String> {
    let client = active_client().await?;
    ensure_once(&client, "records_query", SCHEMA_SQL).await.map_err(|e| format!("records schema: {e}"))?;
    let rows = client
        .query(
            "SELECT connector, table_name, count(*), \
             (SELECT array_agg(DISTINCT k ORDER BY k) FROM (SELECT jsonb_object_keys(r2.row) k FROM llmwiki_record_rows r2 \
               WHERE r2.project_key = r.project_key AND r2.connector = r.connector AND r2.table_name = r.table_name LIMIT 2000) s) \
             FROM llmwiki_record_rows r WHERE project_key = $1 GROUP BY project_key, connector, table_name ORDER BY 1, 2",
            &[&project_key(project_path)],
        )
        .await
        .map_err(|e| format!("records tables: {e}"))?;
    Ok(rows
        .iter()
        .map(|r| RecordTable { connector: r.get(0), table: r.get(1), rows: r.get(2), columns: r.get::<_, Option<Vec<String>>>(3).unwrap_or_default() })
        .collect())
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Filter {
    pub column: String,
    /// eq, ne, gt, gte, lt, lte, contains, in, empty, not_empty
    #[serde(default = "default_op")]
    pub op: String,
    #[serde(default)]
    pub value: Value,
}

fn default_op() -> String {
    "eq".to_string()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Aggregate {
    /// count, sum, avg, min, max, count_distinct
    pub op: String,
    #[serde(default)]
    pub column: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordQuery {
    pub table: String,
    #[serde(default)]
    pub connector: Option<String>,
    #[serde(default)]
    pub filters: Vec<Filter>,
    #[serde(default)]
    pub group_by: Option<String>,
    #[serde(default)]
    pub aggregate: Option<Aggregate>,
    /// A column to sort rows by (no aggregate); `desc` for largest first.
    #[serde(default)]
    pub order_by: Option<String>,
    #[serde(default)]
    pub desc: bool,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// SQL and its text parameters for a query. Columns and values are always
/// parameters: `row->>$n`, never pasted into the statement.
pub fn build_sql(key: &str, q: &RecordQuery) -> Result<(String, Vec<String>), String> {
    if q.table.trim().is_empty() {
        return Err("table is required".into());
    }
    let mut params: Vec<String> = vec![key.to_string(), q.table.trim().to_string()];
    let p = |v: String, params: &mut Vec<String>| -> String {
        params.push(v);
        // Always typed text: Postgres would otherwise take `$n::numeric` as a number.
        format!("(${}::text)", params.len())
    };
    let mut where_sql = String::from("project_key = $1::text AND table_name = $2::text");
    if let Some(c) = q.connector.as_deref().filter(|c| !c.trim().is_empty()) {
        let n = p(c.trim().to_string(), &mut params);
        where_sql.push_str(&format!(" AND connector = {n}"));
    }
    let num = |col: &str| format!("(CASE WHEN (row->>{col}) ~ '^\\s*-?[0-9]+(\\.[0-9]+)?\\s*$' THEN (row->>{col})::numeric END)");
    for f in &q.filters {
        if f.column.trim().is_empty() {
            return Err("every filter needs a column".into());
        }
        let col = p(f.column.trim().to_string(), &mut params);
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let numeric = matches!(&f.value, Value::Number(_)) || matches!(&f.value, Value::String(s) if s.trim().parse::<f64>().is_ok());
        let cond = match f.op.as_str() {
            "eq" => format!("lower(row->>{col}) = lower({})", p(text(&f.value), &mut params)),
            "ne" => format!("lower(coalesce(row->>{col}, '')) <> lower({})", p(text(&f.value), &mut params)),
            "contains" => format!("strpos(lower(row->>{col}), lower({})) > 0", p(text(&f.value), &mut params)),
            "empty" => format!("coalesce(row->>{col}, '') = ''"),
            "not_empty" => format!("coalesce(row->>{col}, '') <> ''"),
            "in" => {
                let list: Vec<String> = f.value.as_array().map(|a| a.iter().map(|v| text(v).to_lowercase()).collect()).unwrap_or_default();
                if list.is_empty() {
                    return Err("\"in\" needs a list of values".into());
                }
                let n = p(serde_json::to_string(&list).unwrap_or_default(), &mut params);
                format!("lower(row->>{col}) IN (SELECT jsonb_array_elements_text({n}::jsonb))")
            }
            op @ ("gt" | "gte" | "lt" | "lte") => {
                let sym = match op {
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    _ => "<=",
                };
                let v = p(text(&f.value).trim().to_string(), &mut params);
                if numeric {
                    format!("{} {sym} ({v})::numeric", num(&col))
                } else {
                    // Dates and other text compare as text (ISO dates sort correctly).
                    format!("(row->>{col}) {sym} {v}")
                }
            }
            other => return Err(format!("unknown filter op {other}")),
        };
        where_sql.push_str(&format!(" AND {cond}"));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, MAX_ROWS);
    let sql = match &q.aggregate {
        Some(agg) => {
            let value = match agg.op.as_str() {
                "count" => "count(*)::numeric".to_string(),
                "count_distinct" | "sum" | "avg" | "min" | "max" => {
                    let column = agg.column.as_deref().filter(|c| !c.trim().is_empty()).ok_or_else(|| format!("{} needs a column", agg.op))?;
                    let col = p(column.trim().to_string(), &mut params);
                    match agg.op.as_str() {
                        "count_distinct" => format!("count(DISTINCT row->>{col})::numeric"),
                        "sum" => format!("sum({})", num(&col)),
                        "avg" => format!("round(avg({}), 4)", num(&col)),
                        "min" => format!("min({})", num(&col)),
                        _ => format!("max({})", num(&col)),
                    }
                }
                other => return Err(format!("unknown aggregate {other}")),
            };
            match q.group_by.as_deref().filter(|g| !g.trim().is_empty()) {
                Some(g) => {
                    let col = p(g.trim().to_string(), &mut params);
                    format!(
                        "SELECT row->>{col} AS key, {value} AS value, count(*) AS rows FROM llmwiki_record_rows WHERE {where_sql} \
                         GROUP BY 1 ORDER BY 2 DESC NULLS LAST, 1 LIMIT {}",
                        limit.min(MAX_GROUPS)
                    )
                }
                None => format!("SELECT NULL::text AS key, {value} AS value, count(*) AS rows FROM llmwiki_record_rows WHERE {where_sql}"),
            }
        }
        None => {
            let order = match q.order_by.as_deref().filter(|o| !o.trim().is_empty()) {
                Some(o) => {
                    let col = p(o.trim().to_string(), &mut params);
                    let dir = if q.desc { "DESC" } else { "ASC" };
                    format!("{} {dir} NULLS LAST, row->>{col} {dir}", num(&col))
                }
                None => "connector, external_id".to_string(),
            };
            format!("SELECT connector, external_id, row::text FROM llmwiki_record_rows WHERE {where_sql} ORDER BY {order} LIMIT {limit}")
        }
    };
    Ok((sql, params))
}

/// Run a query. Aggregates return `{groups: [{key, value, rows}]}`; plain
/// queries return `{rows: [...], matched}`.
pub async fn query(project_path: &str, q: &RecordQuery) -> Result<Value, String> {
    let key = project_key(project_path);
    let (sql, params) = build_sql(&key, q)?;
    let client = active_client().await?;
    ensure_once(&client, "records_query", SCHEMA_SQL).await.map_err(|e| format!("records schema: {e}"))?;
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params.iter().map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
    let rows = client.query(sql.as_str(), &refs).await.map_err(|e| format!("records query: {e}"))?;
    let table = json!({ "table": q.table, "connector": q.connector });
    if q.aggregate.is_some() {
        let groups: Vec<Value> = rows
            .iter()
            .map(|r| {
                let value: Option<rust_decimal_like::Num> = r.try_get::<_, Option<rust_decimal_like::Num>>(1).ok().flatten();
                json!({ "key": r.get::<_, Option<String>>(0), "value": value.map(|v| v.0), "rows": r.get::<_, i64>(2) })
            })
            .collect();
        return Ok(json!({ "source": table, "groups": groups }));
    }
    // How many matched in all (the rows shown are limited).
    let mut count_q = q.clone();
    count_q.aggregate = Some(Aggregate { op: "count".into(), column: None });
    count_q.group_by = None;
    let (count_sql, count_params) = build_sql(&key, &count_q)?;
    let count_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = count_params.iter().map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
    let matched: i64 = client.query_one(count_sql.as_str(), &count_refs).await.map_err(|e| format!("records count: {e}"))?.get(2);
    let out: Vec<Value> = rows
        .iter()
        .map(|r| json!({ "connector": r.get::<_, String>(0), "id": r.get::<_, String>(1), "row": serde_json::from_str::<Value>(&r.get::<_, String>(2)).unwrap_or(Value::Null) }))
        .collect();
    Ok(json!({ "source": table, "matched": matched, "rows": out }))
}

// ── For the chat agent ──────────────────────────────────────────────────

/// Questions that ask for counting or adding up: worth a records query.
pub fn looks_aggregate(question: &str) -> bool {
    let q = format!(" {} ", question.to_lowercase());
    [
        " how many ", " how much ", " count ", " number of ", " total ", " sum ", " average ", " avg ", " mean ", " median ",
        " maximum ", " minimum ", " highest ", " lowest ", " largest ", " smallest ", " most ", " least ", " per ", " each ",
        " list all ", " all the ", " every ", " top ", " more than ", " less than ", " over ", " under ", " between ",
    ]
    .iter()
    .any(|w| q.contains(w))
}

/// A sample row per table, so the model sees what values look like.
async fn sample_rows(project_path: &str, tables: &[RecordTable]) -> Vec<Value> {
    let mut out = Vec::new();
    for t in tables.iter().take(12) {
        let q = RecordQuery { table: t.table.clone(), connector: Some(t.connector.clone()), limit: Some(2), ..Default::default() };
        if let Ok(v) = query(project_path, &q).await {
            out.push(json!({ "connector": t.connector, "table": t.table, "rows": t.rows, "columns": t.columns, "sample": v["rows"].as_array().map(|r| r.iter().map(|x| x["row"].clone()).collect::<Vec<_>>()).unwrap_or_default() }));
        }
    }
    out
}

const PLAN_SYSTEM: &str = "You turn a question into one query over the project's synced tables. Reply with JSON only.";

fn plan_prompt(question: &str, tables: &[Value]) -> String {
    format!(
        "Tables (connector, table, row count, columns, sample rows):\n{}\n\nQuestion: {question}\n\n\
         If the question needs counting, adding up, ranking or listing rows of one of these tables, reply with \
         {{\"table\": \"...\", \"connector\": \"...\", \"filters\": [{{\"column\": \"...\", \"op\": \"eq|ne|gt|gte|lt|lte|contains|in|empty|not_empty\", \"value\": ...}}], \
         \"groupBy\": \"column or null\", \"aggregate\": {{\"op\": \"count|count_distinct|sum|avg|min|max\", \"column\": \"... or null for count\"}} or null, \
         \"orderBy\": \"column or null\", \"desc\": true|false, \"limit\": 20}}. \
         Use only columns listed for that table; values as they appear in the samples. To find rows linked to a named \
         thing in another table, filter on that table's key column with the key from its samples only if it is shown; \
         otherwise reply {{\"none\": true}}. Reply {{\"none\": true}} when no table answers the question.",
        serde_json::to_string_pretty(tables).unwrap_or_default()
    )
}

fn extract_json(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end > start).then(|| &raw[start..=end])
}

/// Markdown for a query result, with the query described in words.
pub fn describe(q: &RecordQuery, result: &Value) -> String {
    let mut text = format!("Exact query over synced table `{}`", q.table);
    if let Some(c) = q.connector.as_deref() {
        text.push_str(&format!(" (connector {c})"));
    }
    let filters: Vec<String> = q.filters.iter().map(|f| format!("{} {} {}", f.column, f.op, f.value)).collect();
    if !filters.is_empty() {
        text.push_str(&format!(", where {}", filters.join(" and ")));
    }
    text.push_str(".\n\n");
    if let Some(groups) = result["groups"].as_array() {
        let label = q.aggregate.as_ref().map(|a| format!("{}{}", a.op, a.column.as_deref().map(|c| format!("({c})")).unwrap_or_default())).unwrap_or_default();
        match q.group_by.as_deref() {
            Some(g) => {
                text.push_str(&format!("| {g} | {label} | rows |\n|---|---|---|\n"));
                for gr in groups {
                    text.push_str(&format!("| {} | {} | {} |\n", gr["key"].as_str().unwrap_or("(empty)"), gr["value"], gr["rows"]));
                }
            }
            None => {
                if let Some(gr) = groups.first() {
                    text.push_str(&format!("{label} = {} (over {} rows)\n", gr["value"], gr["rows"]));
                }
            }
        }
    } else if let Some(rows) = result["rows"].as_array() {
        text.push_str(&format!("{} row(s) matched; showing {}.\n\n", result["matched"], rows.len()));
        for r in rows.iter().take(30) {
            text.push_str(&format!("- {}\n", r["row"]));
        }
    }
    text
}

/// Answer a counting/summing question from synced tables: the model writes a
/// structured query (never SQL), it runs here, and the exact result comes
/// back as a reference the answer can cite. None when no table fits.
pub async fn answer_question(
    project_path: &str,
    question: &str,
    llm: &crate::agent::provider::LlmConfig,
) -> Result<Option<crate::agent::types::AgentReference>, String> {
    let tables = list_tables(project_path).await?;
    eprintln!("[records] {} synced table(s) in {project_path} for: {question}", tables.len());
    if tables.is_empty() {
        return Ok(None);
    }
    let samples = sample_rows(project_path, &tables).await;
    let client = crate::agent::provider::LlmClient::new(llm.clone())?.structured_task_config(1_200);
    let raw = client.generate_text(PLAN_SYSTEM, &plan_prompt(question, &samples), &[]).await?;
    let Some(json_text) = extract_json(&raw) else {
        eprintln!("[records] no query planned (no JSON): {}", raw.chars().take(200).collect::<String>());
        return Ok(None);
    };
    let mut plan: Value = serde_json::from_str(json_text).map_err(|e| format!("records plan: {e}"))?;
    if plan.get("none").and_then(Value::as_bool) == Some(true) {
        eprintln!("[records] the model found no table for: {question}");
        return Ok(None);
    }
    // Nulls mean "not set"; "shop-db/orders" names connector and table.
    if let Some(obj) = plan.as_object_mut() {
        obj.retain(|_, v| !v.is_null());
        if let Some(Value::String(t)) = obj.get("table").cloned() {
            if let Some((c, name)) = t.split_once('/') {
                obj.insert("table".into(), Value::String(name.to_string()));
                obj.entry("connector").or_insert(Value::String(c.to_string()));
            }
        }
        if let Some(Value::Object(agg)) = obj.get_mut("aggregate") {
            agg.retain(|_, v| !v.is_null());
        }
    }
    let q: RecordQuery = serde_json::from_value(plan.clone()).map_err(|e| format!("records plan {plan}: {e}"))?;
    if !tables.iter().any(|t| t.table == q.table) {
        eprintln!("[records] planned an unknown table: {plan}");
        return Ok(None);
    }
    eprintln!("[records] query for {question:?}: {plan}");
    let result = query(project_path, &q).await?;
    let connector = q.connector.clone().or_else(|| tables.iter().find(|t| t.table == q.table).map(|t| t.connector.clone())).unwrap_or_default();
    Ok(Some(crate::agent::types::AgentReference {
        title: format!("Records: {connector}/{}", q.table),
        path: format!("records/{connector}/{}", q.table),
        kind: "records".to_string(),
        snippet: Some(describe(&q, &result)),
        score: Some(1.0),
        knowledge_context: None,
    }))
}

/// Postgres `numeric` read as text, then as a JSON number when it is one.
mod rust_decimal_like {
    use tokio_postgres::types::{FromSql, Type};

    pub struct Num(pub serde_json::Value);

    impl<'a> FromSql<'a> for Num {
        fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
            Ok(Num(numeric_value(raw)))
        }
        fn accepts(ty: &Type) -> bool {
            *ty == Type::NUMERIC
        }
    }

    /// Decode Postgres' binary NUMERIC (base-10000 digits).
    fn numeric_value(raw: &[u8]) -> serde_json::Value {
        if raw.len() < 8 {
            return serde_json::Value::Null;
        }
        let ndigits = i16::from_be_bytes([raw[0], raw[1]]) as usize;
        let weight = i16::from_be_bytes([raw[2], raw[3]]) as i32;
        let sign = u16::from_be_bytes([raw[4], raw[5]]);
        let dscale = u16::from_be_bytes([raw[6], raw[7]]) as usize;
        if sign == 0xC000 {
            return serde_json::Value::Null; // NaN
        }
        let mut int_part = String::new();
        let mut frac_part = String::new();
        for i in 0..ndigits {
            let d = u16::from_be_bytes([raw[8 + 2 * i], raw[9 + 2 * i]]);
            let pos = weight - i as i32;
            if pos >= 0 {
                if int_part.is_empty() {
                    int_part.push_str(&d.to_string());
                } else {
                    int_part.push_str(&format!("{d:04}"));
                }
            } else {
                frac_part.push_str(&format!("{d:04}"));
            }
        }
        // Zero-filled groups between the last digit and the decimal point.
        let last_pos = weight - ndigits as i32 + 1;
        if ndigits > 0 && last_pos > 0 {
            for _ in 0..last_pos {
                int_part.push_str("0000");
            }
        }
        // Leading zero groups after the point when weight < -1.
        if weight < -1 {
            frac_part = "0000".repeat((-weight - 1) as usize) + &frac_part;
        }
        if int_part.is_empty() {
            int_part.push('0');
        }
        frac_part.truncate(dscale);
        while frac_part.len() < dscale {
            frac_part.push('0');
        }
        let text = if dscale > 0 { format!("{int_part}.{frac_part}") } else { int_part };
        let text = if sign == 0x4000 { format!("-{text}") } else { text };
        text.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(serde_json::Value::Number).unwrap_or(serde_json::Value::String(text))
    }

    #[cfg(test)]
    mod tests {
        use super::numeric_value;

        fn enc(ndigits: i16, weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend(ndigits.to_be_bytes());
            v.extend(weight.to_be_bytes());
            v.extend(sign.to_be_bytes());
            v.extend(dscale.to_be_bytes());
            for d in digits {
                v.extend(d.to_be_bytes());
            }
            v
        }

        #[test]
        fn decodes_numerics() {
            assert_eq!(numeric_value(&enc(2, 1, 0, 0, &[6, 3350])), serde_json::json!(63350.0)); // 63350
            assert_eq!(numeric_value(&enc(2, 0, 0, 2, &[12, 5000])), serde_json::json!(12.5));
            assert_eq!(numeric_value(&enc(1, 1, 0, 0, &[48])), serde_json::json!(480000.0));
            assert_eq!(numeric_value(&enc(1, -1, 0x4000, 4, &[25])), serde_json::json!(-0.0025));
            assert_eq!(numeric_value(&enc(0, 0, 0, 0, &[])), serde_json::json!(0.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_questions_and_results_are_described() {
        assert!(looks_aggregate("How many open orders does Halcyon have?"));
        assert!(looks_aggregate("total order value per customer"));
        assert!(!looks_aggregate("What does Halcyon Freight do?"));
        let q = RecordQuery {
            table: "orders".into(),
            filters: vec![Filter { column: "status".into(), op: "eq".into(), value: json!("open") }],
            group_by: Some("customer_id".into()),
            aggregate: Some(Aggregate { op: "sum".into(), column: Some("amount".into()) }),
            ..Default::default()
        };
        let text = describe(&q, &json!({"groups": [{"key": "c1", "value": 15200.0, "rows": 2}]}));
        assert!(text.contains("where status eq \"open\"") && text.contains("| customer_id | sum(amount) | rows |") && text.contains("| c1 | 15200.0 | 2 |"), "{text}");
        assert_eq!(extract_json("Sure: {\"none\": true} ok"), Some("{\"none\": true}"));
    }

    #[test]
    fn queries_keep_columns_and_values_as_parameters() {
        let q = RecordQuery {
            table: "orders".into(),
            filters: vec![
                Filter { column: "status".into(), op: "eq".into(), value: json!("open") },
                Filter { column: "amount".into(), op: "gt".into(), value: json!(1000) },
                Filter { column: "x'; DROP TABLE t; --".into(), op: "contains".into(), value: json!("a") },
            ],
            group_by: Some("customer_id".into()),
            aggregate: Some(Aggregate { op: "sum".into(), column: Some("amount".into()) }),
            ..Default::default()
        };
        let (sql, params) = build_sql("p", &q).unwrap();
        assert!(!sql.contains("DROP") && !sql.contains("status") && !sql.contains("open"), "{sql}");
        assert!(params.contains(&"x'; DROP TABLE t; --".to_string()));
        assert!(sql.contains("GROUP BY 1"));
        assert!(build_sql("p", &RecordQuery { table: "t".into(), aggregate: Some(Aggregate { op: "sum".into(), column: None }), ..Default::default() }).is_err());
        assert!(build_sql("p", &RecordQuery { table: "t".into(), filters: vec![Filter { column: "a".into(), op: "like".into(), value: json!("x") }], ..Default::default() }).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn counts_and_sums_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = format!("/tmp/records-query-{}", uuid::Uuid::new_v4());
        let rows: Vec<Map<String, Value>> = vec![
            json!({"id": 1, "status": "open", "amount": 1200.5, "customer_id": "c1", "_dlt_id": "x"}),
            json!({"id": 2, "status": "paid", "amount": 300, "customer_id": "c1"}),
            json!({"id": 3, "status": "open", "amount": "50", "customer_id": "c2"}),
        ]
        .into_iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();
        let pairs: Vec<(String, &Map<String, Value>)> = rows.iter().map(|r| (r["id"].to_string(), r)).collect();
        store_rows(&project, "shop", "orders", &pairs).await.unwrap();
        let sum = |filters: Vec<Filter>, group: Option<&str>| RecordQuery {
            table: "orders".into(),
            filters,
            group_by: group.map(String::from),
            aggregate: Some(Aggregate { op: "sum".into(), column: Some("amount".into()) }),
            ..Default::default()
        };
        let all = query(&project, &sum(vec![], None)).await.unwrap();
        assert_eq!(all["groups"][0]["value"], json!(1550.5), "{all}");
        let open = query(&project, &sum(vec![Filter { column: "status".into(), op: "eq".into(), value: json!("OPEN") }], None)).await.unwrap();
        assert_eq!(open["groups"][0]["value"], json!(1250.5));
        assert_eq!(open["groups"][0]["rows"], json!(2));
        let per = query(&project, &sum(vec![], Some("customer_id"))).await.unwrap();
        assert_eq!(per["groups"][0], json!({"key": "c1", "value": 1500.5, "rows": 2}), "{per}");
        let big = query(&project, &RecordQuery { table: "orders".into(), filters: vec![Filter { column: "amount".into(), op: "gte".into(), value: json!("300") }], order_by: Some("amount".into()), desc: true, ..Default::default() }).await.unwrap();
        assert_eq!(big["matched"], json!(2));
        assert_eq!(big["rows"][0]["row"]["amount"], json!(1200.5));
        assert!(big["rows"][0]["row"].get("_dlt_id").is_none());
        forget_row(&project, "shop", "orders", "1").await.unwrap();
        let after = query(&project, &RecordQuery { table: "orders".into(), aggregate: Some(Aggregate { op: "count".into(), column: None }), ..Default::default() }).await.unwrap();
        assert_eq!(after["groups"][0]["value"], json!(2.0));
        let tables = list_tables(&project).await.unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].rows, 2);
        assert!(tables[0].columns.contains(&"amount".to_string()));
    }
}
