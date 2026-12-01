//! Agent memory: what users and agents tell the assistant, kept per project
//! and scoped by `user_id` / `agent_id` / `run_id` (the same scopes as mem0,
//! so its API shape carries over). Stored in Postgres next to the source
//! index.
//!
//! - Memories are fallible context, never document evidence.
//! - Every change is recorded in `llmwiki_memory_history`. A replaced memory
//!   is closed (`valid_to`) instead of deleted, so past answers can still be
//!   explained.
//! - Deleting a memory removes its text everywhere (right to erasure). The
//!   history keeps only an event row without content.
//! - Writing with `infer` runs one additive LLM extraction. It sees the most
//!   similar existing memories under small integer ids, so the model cannot
//!   invent ids, and may only ADD or REPLACE.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Client;

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, embed_texts, embedding_usable, project_key, vector_literal, write_lock};

const RRF_K: f64 = 60.0;
const DUPLICATE_SIMILARITY: f64 = 0.92;
const MAX_MEMORY_CHARS: usize = 1_000;
const CONTEXT_MEMORIES: i64 = 8;
/// Vector matches below this cosine similarity are not related enough.
const MIN_SIMILARITY: f64 = 0.2;

pub const KINDS: &[&str] = &["fact", "preference", "procedure", "project_context", "correction", "event"];

const SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS llmwiki_memories (
    id              bigserial   PRIMARY KEY,
    tenant_id       text        NOT NULL DEFAULT 'local',
    project_key     text        NOT NULL,
    user_id         text        NOT NULL DEFAULT '',
    agent_id        text        NOT NULL DEFAULT '',
    run_id          text        NOT NULL DEFAULT '',
    kind            text        NOT NULL DEFAULT 'fact',
    origin          text        NOT NULL DEFAULT 'user_stated',
    content         text        NOT NULL,
    quote           text        NOT NULL DEFAULT '',
    session_id      text        NOT NULL DEFAULT '',
    confidence      real        NOT NULL DEFAULT 0.9,
    metadata        jsonb       NOT NULL DEFAULT '{}'::jsonb,
    embedding_model text,
    dims            integer,
    embedding       vector,
    tsv             tsvector GENERATED ALWAYS AS (to_tsvector('simple', content)) STORED,
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    valid_to        timestamptz,
    expires_at      timestamptz,
    replaced_by     bigint
);
CREATE INDEX IF NOT EXISTS llmwiki_memories_scope ON llmwiki_memories (project_key, user_id, agent_id, run_id) WHERE valid_to IS NULL;
CREATE INDEX IF NOT EXISTS llmwiki_memories_tsv ON llmwiki_memories USING gin (tsv);
CREATE TABLE IF NOT EXISTS llmwiki_memory_history (
    id          bigserial   PRIMARY KEY,
    memory_id   bigint      NOT NULL,
    project_key text        NOT NULL,
    event       text        NOT NULL,
    old_content text,
    new_content text,
    actor       text        NOT NULL DEFAULT '',
    at          timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_memory_history_memory ON llmwiki_memory_history (memory_id, at);
"#;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    use std::sync::{Mutex, OnceLock};
    static READY: OnceLock<Mutex<std::collections::BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    client.batch_execute(SCHEMA_SQL).await.map_err(|err| db("memory schema", err))?;
    if let Ok(mut set) = READY.get_or_init(Default::default).lock() {
        set.insert(id);
    }
    Ok(())
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

// ── Types ───────────────────────────────────────────────────────────────

/// Who a memory belongs to. Empty fields mean "not set". Filters match
/// exactly on every field that is set.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryScope {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub run_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub id: i64,
    pub content: String,
    pub kind: String,
    pub origin: String,
    pub user_id: String,
    pub agent_id: String,
    pub run_id: String,
    pub quote: String,
    pub session_id: String,
    pub confidence: f32,
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMemory {
    pub content: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default, flatten)]
    pub scope: MemoryScope,
    #[serde(default)]
    pub quote: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub metadata: Option<Value>,
    /// RFC 3339 timestamp or YYYY-MM-DD.
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEvent {
    pub id: i64,
    pub memory: String,
    /// ADD, UPDATE (refreshed duplicate), REPLACE (old memory closed), NONE.
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryHistoryEntry {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_content: Option<String>,
    pub actor: String,
    pub at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

const SELECT_COLUMNS: &str = "id, content, kind, origin, user_id, agent_id, run_id, quote, session_id, confidence, metadata::text, \
     to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(valid_to AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), replaced_by";

fn row_to_memory(row: &tokio_postgres::Row) -> Memory {
    Memory {
        id: row.get(0),
        content: row.get(1),
        kind: row.get(2),
        origin: row.get(3),
        user_id: row.get(4),
        agent_id: row.get(5),
        run_id: row.get(6),
        quote: row.get(7),
        session_id: row.get(8),
        confidence: row.get(9),
        metadata: serde_json::from_str(row.get::<_, &str>(10)).unwrap_or(Value::Null),
        created_at: row.get(11),
        updated_at: row.get(12),
        valid_to: row.get(13),
        expires_at: row.get(14),
        replaced_by: row.get(15),
        score: None,
    }
}

fn normalize_kind(kind: Option<&str>) -> String {
    let kind = kind.unwrap_or("fact").trim().to_ascii_lowercase().replace([' ', '-'], "_");
    if KINDS.contains(&kind.as_str()) { kind } else { "fact".to_string() }
}

fn clean_content(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_MEMORY_CHARS).collect()
}

/// Comparison key for exact duplicates: lowercase words only.
fn canonical(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Scope filter appended to a WHERE clause; parameters start at `$first`.
pub(crate) fn scope_filter(scope: &MemoryScope, first: usize, params: &mut Vec<String>) -> String {
    let mut sql = String::new();
    for (column, value) in [("user_id", &scope.user_id), ("agent_id", &scope.agent_id), ("run_id", &scope.run_id)] {
        if !value.trim().is_empty() {
            params.push(value.trim().to_string());
            sql.push_str(&format!(" AND {column} = ${}", first + params.len() - 1));
        }
    }
    sql
}

fn parse_expiry(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let date_only = value.len() == 10 && value.as_bytes()[4] == b'-' && value.as_bytes()[7] == b'-';
    let valid = date_only || chrono::DateTime::parse_from_rfc3339(value).is_ok();
    if !valid {
        return Err(format!("expiresAt must be YYYY-MM-DD or an RFC 3339 time, got {value}"));
    }
    Ok(Some(if date_only { format!("{value}T23:59:59Z") } else { value.to_string() }))
}

async fn record(client: &Client, key: &str, memory_id: i64, event: &str, old: Option<&str>, new: Option<&str>, actor: &str) -> Result<(), String> {
    client
        .execute(
            "INSERT INTO llmwiki_memory_history (memory_id, project_key, event, old_content, new_content, actor) VALUES ($1,$2,$3,$4,$5,$6)",
            &[&memory_id, &key, &event, &old, &new, &actor],
        )
        .await
        .map_err(|err| db("memory history", err))?;
    Ok(())
}

async fn embed_one(text: &str, embedding: Option<&SearchEmbeddingConfig>) -> Option<(String, i32, String)> {
    let cfg = embedding.filter(|cfg| embedding_usable(cfg))?;
    match embed_texts(&[text.to_string()], cfg).await {
        Ok(mut vectors) if !vectors.is_empty() && !vectors[0].is_empty() => {
            let vector = vectors.remove(0);
            Some((cfg.model.trim().to_string(), vector.len() as i32, vector_literal(&vector)))
        }
        Ok(_) => None,
        Err(err) => {
            eprintln!("[Memory] embedding skipped: {err}");
            None
        }
    }
}

// ── Write ───────────────────────────────────────────────────────────────

/// Store one memory as given (no LLM). An existing active memory in the
/// same scope with the same words, or embedding similarity ≥ 0.92, is
/// refreshed instead of duplicated.
pub async fn add_memory(project_path: &str, input: NewMemory, embedding: Option<&SearchEmbeddingConfig>) -> Result<MemoryEvent, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    add_with_client(&client, &key, input, embedding).await
}

async fn add_with_client(client: &Client, key: &str, input: NewMemory, embedding: Option<&SearchEmbeddingConfig>) -> Result<MemoryEvent, String> {
    let content = clean_content(&input.content);
    if content.is_empty() {
        return Err("memory content is empty".to_string());
    }
    let expires_at = parse_expiry(input.expires_at.as_deref())?;
    let kind = normalize_kind(input.kind.as_deref());
    let origin = match input.origin.as_deref() {
        Some("agent_inferred") => "agent_inferred",
        _ => "user_stated",
    };
    let confidence: f32 = if origin == "user_stated" { 0.9 } else { 0.6 };
    let vector = embed_one(&content, embedding).await;

    if let Some(existing) = find_duplicate(client, key, &input.scope, &content, vector.as_ref()).await? {
        client
            .execute("UPDATE llmwiki_memories SET updated_at = now() WHERE id = $1", &[&existing.0])
            .await
            .map_err(|err| db("memory refresh", err))?;
        record(client, key, existing.0, "CONFIRM", None, None, origin).await?;
        return Ok(MemoryEvent { id: existing.0, memory: existing.1, event: "UPDATE".to_string(), previous: None });
    }

    let metadata = input.metadata.unwrap_or_else(|| Value::Object(Default::default())).to_string();
    let (model, dims, literal) = match vector {
        Some((model, dims, literal)) => (Some(model), Some(dims), Some(literal)),
        None => (None, None, None),
    };
    let row = client
        .query_one(
            "INSERT INTO llmwiki_memories (project_key, user_id, agent_id, run_id, kind, origin, content, quote, session_id, confidence, metadata, \
             embedding_model, dims, embedding, expires_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11::text::jsonb,$12,$13,$14::text::vector,$15::text::timestamptz) RETURNING id",
            &[
                &key,
                &input.scope.user_id.trim(),
                &input.scope.agent_id.trim(),
                &input.scope.run_id.trim(),
                &kind,
                &origin,
                &content,
                &input.quote.chars().take(500).collect::<String>(),
                &input.session_id,
                &confidence,
                &metadata,
                &model,
                &dims,
                &literal,
                &expires_at,
            ],
        )
        .await
        .map_err(|err| db("memory insert", err))?;
    let id: i64 = row.get(0);
    record(client, key, id, "ADD", None, Some(&content), origin).await?;
    Ok(MemoryEvent { id, memory: content, event: "ADD".to_string(), previous: None })
}

async fn find_duplicate(
    client: &Client,
    key: &str,
    scope: &MemoryScope,
    content: &str,
    vector: Option<&(String, i32, String)>,
) -> Result<Option<(i64, String)>, String> {
    let mut params: Vec<String> = Vec::new();
    let sql = format!(
        "SELECT id, content FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL \
         AND user_id = {u} AND agent_id = {a} AND run_id = {r}",
        u = exact_or_empty(scope.user_id.trim(), &mut params, 2),
        a = exact_or_empty(scope.agent_id.trim(), &mut params, 2),
        r = exact_or_empty(scope.run_id.trim(), &mut params, 2),
    );
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory duplicate check", err))?;
    let wanted = canonical(content);
    if let Some(row) = rows.iter().find(|row| canonical(row.get::<_, &str>(1)) == wanted) {
        return Ok(Some((row.get(0), row.get(1))));
    }
    let Some((model, dims, literal)) = vector else { return Ok(None) };
    let ids: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let best = client
        .query_opt(
            "SELECT id, content, 1 - (embedding::text::vector <=> $4::text::vector) FROM llmwiki_memories \
             WHERE id = ANY($1) AND embedding_model = $2 AND dims = $3 ORDER BY embedding::text::vector <=> $4::text::vector LIMIT 1",
            &[&ids, model, dims, literal],
        )
        .await
        .map_err(|err| db("memory similarity", err))?;
    Ok(best.filter(|row| row.get::<_, f64>(2) >= DUPLICATE_SIMILARITY).map(|row| (row.get(0), row.get(1))))
}

/// Scope column must equal the given value, or be empty when none is given,
/// so a user-level memory is not a duplicate of a run-level one.
fn exact_or_empty(value: &str, params: &mut Vec<String>, first: usize) -> String {
    if value.is_empty() {
        "''".to_string()
    } else {
        params.push(value.to_string());
        format!("${}", first + params.len() - 1)
    }
}

/// Close a memory and point it at its replacement (kept in history).
async fn close_memory(client: &Client, key: &str, old_id: i64, new_id: Option<i64>, actor: &str) -> Result<Option<String>, String> {
    let row = client
        .query_opt(
            "UPDATE llmwiki_memories SET valid_to = now(), replaced_by = $3, updated_at = now() \
             WHERE id = $1 AND project_key = $2 AND valid_to IS NULL RETURNING content",
            &[&old_id, &key, &new_id],
        )
        .await
        .map_err(|err| db("memory close", err))?;
    let old = row.map(|r| r.get::<_, String>(0));
    if let Some(old) = &old {
        record(client, key, old_id, "REPLACE", Some(old), None, actor).await?;
    }
    Ok(old)
}

// ── LLM extraction ──────────────────────────────────────────────────────

const EXTRACTION_SYSTEM: &str = "You maintain long-term memory. From the conversation, extract durable facts worth remembering about the people in it: who they are, their work, relationships, preferences, plans, the events they take part in, corrections and instructions. Rules:\n\
- One atomic statement per memory, in the third person. When the conversation names the people, use their names (\"Caroline joined a support group\"); otherwise write \"User\" for the person talking to the assistant (\"User prefers page citations\").\n\
- A message may start with a date in brackets: the day it was said. Give every event an absolute date: resolve \"yesterday\", \"last week\" or \"next month\" against that day and write the date in the memory (\"Caroline went to an LGBTQ support group on 7 May 2023\"). Never write a relative date.\n\
- Only what the conversation states or the person confirms. Never invent.\n\
- Skip greetings, small talk, one-off questions, and facts that are only document content the assistant looked up.\n\
- kind is one of: fact, preference, procedure, project_context, correction, event.\n\
- If a new memory contradicts or updates an existing one, set \"replaces\" to that existing memory's number.\n\
- If nothing is worth remembering, return {\"memories\": []}.\n\
Reply with JSON only: {\"memories\": [{\"text\": \"...\", \"kind\": \"event\", \"replaces\": 2}]}";

#[derive(Debug, Clone, Deserialize, PartialEq)]
struct Extracted {
    text: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    replaces: Option<i64>,
}

fn extraction_prompt(messages: &[ChatMessage], existing: &[(i64, String)]) -> String {
    let mut prompt = String::from("Existing memories (number: text):\n");
    if existing.is_empty() {
        prompt.push_str("(none)\n");
    }
    for (number, (_, text)) in existing.iter().enumerate() {
        prompt.push_str(&format!("{}: {}\n", number + 1, text));
    }
    prompt.push_str("\nConversation:\n");
    for message in messages {
        let content: String = message.content.chars().take(4_000).collect();
        prompt.push_str(&format!("{}: {}\n", message.role, content));
    }
    prompt
}

fn parse_extracted(raw: &str, existing_count: usize) -> Result<Vec<Extracted>, String> {
    let start = raw.find('{').ok_or("no JSON object in reply")?;
    let end = raw.rfind('}').ok_or("no JSON object in reply")?;
    let value: Value = serde_json::from_str(&raw[start..=end]).map_err(|err| format!("invalid JSON: {err}"))?;
    let items: Vec<Extracted> = serde_json::from_value(value.get("memories").cloned().unwrap_or(Value::Array(vec![])))
        .map_err(|err| format!("invalid memories: {err}"))?;
    Ok(items
        .into_iter()
        .filter(|m| !m.text.trim().is_empty())
        .map(|mut m| {
            // Numbers outside the list are ignored rather than trusted.
            if m.replaces.is_some_and(|n| n < 1 || n as usize > existing_count) {
                m.replaces = None;
            }
            m
        })
        .collect())
}

/// Extract memories from messages with the LLM and store them. Existing
/// memories that the new ones replace are closed, with history.
pub async fn add_from_messages(
    project_path: &str,
    messages: &[ChatMessage],
    scope: &MemoryScope,
    session_id: &str,
    llm: &LlmConfig,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<MemoryEvent>, String> {
    if messages.is_empty() {
        return Ok(Vec::new());
    }
    // The messages as written stay searchable next to what is extracted.
    if let Err(err) = crate::commands::conversation::record(project_path, messages, scope, session_id, embedding).await {
        eprintln!("[Memory] keeping the conversation failed: {err}");
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let joined = messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n");
    let similar = search_with_client(&client, &key, &joined, scope, 10, embedding, false).await?;
    let existing: Vec<(i64, String)> = similar.into_iter().map(|m| (m.id, m.content)).collect();
    let llm_client = LlmClient::new(llm.clone())?;
    let raw = llm_client.generate_text(EXTRACTION_SYSTEM, &extraction_prompt(messages, &existing), &[]).await?;
    let extracted = parse_extracted(&raw, existing.len())?;
    let quote: String = messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.chars().take(300).collect())
        .unwrap_or_default();
    let mut events = Vec::new();
    for item in extracted {
        let event = add_with_client(
            &client,
            &key,
            NewMemory {
                content: item.text,
                kind: item.kind,
                origin: Some("agent_inferred".to_string()),
                scope: scope.clone(),
                quote: quote.clone(),
                session_id: session_id.to_string(),
                ..Default::default()
            },
            embedding,
        )
        .await?;
        let mut event = event;
        if let Some(number) = item.replaces {
            let (old_id, _) = &existing[number as usize - 1];
            if *old_id != event.id {
                if let Some(previous) = close_memory(&client, &key, *old_id, Some(event.id), "agent_inferred").await? {
                    event.event = "REPLACE".to_string();
                    event.previous = Some(previous);
                }
            }
        }
        events.push(event);
    }
    Ok(events)
}

// ── Read ────────────────────────────────────────────────────────────────

/// Active, unexpired memories in scope, ranked by vector + keyword (RRF).
/// Without a usable embedding, keyword only.
pub async fn search_memories(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    search_with_client(&client, &project_key(project_path), query, scope, limit, embedding, true).await
}

async fn search_with_client(
    client: &Client,
    key: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    include_keyword_only: bool,
) -> Result<Vec<Memory>, String> {
    let limit = limit.clamp(1, 100);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let base = format!(
        "project_key = $1 AND valid_to IS NULL AND (expires_at IS NULL OR expires_at > now()){filter}"
    );
    let mut fused: BTreeMap<i64, f64> = BTreeMap::new();
    let vector = embed_one(query, embedding).await;
    if let Some((model, dims, literal)) = vector.as_ref() {
        let n = params.len();
        let sql = format!(
            "SELECT id FROM llmwiki_memories WHERE {base} AND embedding_model = ${} AND dims = ${} \
             AND 1 - (embedding::text::vector <=> ${n4}::text::vector) >= {MIN_SIMILARITY} \
             ORDER BY embedding::text::vector <=> ${n4}::text::vector LIMIT 40",
            n + 2, n + 3, n4 = n + 4
        );
        let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
        for p in &params {
            refs.push(p);
        }
        refs.push(model);
        refs.push(dims);
        refs.push(literal);
        let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory vector search", err))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    if include_keyword_only || vector.is_none() {
        if let Some(tsquery) = crate::commands::source_index::build_tsquery(query) {
            let n = params.len();
            let sql = format!(
                "SELECT id FROM llmwiki_memories, to_tsquery('simple', ${}) q WHERE {base} AND tsv @@ q \
                 ORDER BY ts_rank_cd(tsv, q) DESC LIMIT 40",
                n + 2
            );
            let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
            for p in &params {
                refs.push(p);
            }
            refs.push(&tsquery);
            let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory keyword search", err))?;
            for (rank, row) in rows.iter().enumerate() {
                *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            }
        }
    }
    if fused.is_empty() {
        return Ok(Vec::new());
    }
    let mut ranked: Vec<(i64, f64)> = fused.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(limit as usize);
    let ids: Vec<i64> = ranked.iter().map(|(id, _)| *id).collect();
    let scores: HashMap<i64, f64> = ranked.into_iter().collect();
    let rows = client
        .query(&format!("SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE id = ANY($1)"), &[&ids])
        .await
        .map_err(|err| db("memory fetch", err))?;
    let mut out: Vec<Memory> = rows
        .iter()
        .map(|row| {
            let mut memory = row_to_memory(row);
            memory.score = scores.get(&memory.id).copied();
            memory
        })
        .collect();
    out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
}

/// Memories in scope, newest first. `include_closed` adds replaced ones.
pub async fn list_memories(project_path: &str, scope: &MemoryScope, limit: i64, include_closed: bool) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let closed = if include_closed { "" } else { " AND valid_to IS NULL" };
    let n = params.len();
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1{closed}{filter} ORDER BY updated_at DESC LIMIT ${}",
        n + 2
    );
    let limit = limit.clamp(1, 1_000);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    refs.push(&limit);
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory list", err))?;
    Ok(rows.iter().map(row_to_memory).collect())
}

pub async fn get_memory(project_path: &str, id: i64) -> Result<Option<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let row = client
        .query_opt(
            &format!("SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE id = $1 AND project_key = $2"),
            &[&id, &project_key(project_path)],
        )
        .await
        .map_err(|err| db("memory get", err))?;
    Ok(row.as_ref().map(row_to_memory))
}

/// Edit a memory's text in place (history keeps the old text).
pub async fn update_memory(project_path: &str, id: i64, content: &str, embedding: Option<&SearchEmbeddingConfig>) -> Result<Memory, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let content = clean_content(content);
    if content.is_empty() {
        return Err("memory content is empty".to_string());
    }
    let vector = embed_one(&content, embedding).await;
    let (model, dims, literal) = match vector {
        Some((m, d, l)) => (Some(m), Some(d), Some(l)),
        None => (None, None, None),
    };
    let _guard = write_lock().lock().await;
    let old = client
        .query_opt("SELECT content FROM llmwiki_memories WHERE id = $1 AND project_key = $2", &[&id, &key])
        .await
        .map_err(|err| db("memory lookup", err))?
        .map(|r| r.get::<_, String>(0))
        .ok_or_else(|| format!("Unknown memory: {id}"))?;
    client
        .execute(
            "UPDATE llmwiki_memories SET content = $3, embedding_model = $4, dims = $5, embedding = $6::text::vector, \
             origin = 'user_stated', confidence = 0.9, updated_at = now() WHERE id = $1 AND project_key = $2",
            &[&id, &key, &content, &model, &dims, &literal],
        )
        .await
        .map_err(|err| db("memory update", err))?;
    record(&client, &key, id, "UPDATE", Some(&old), Some(&content), "user").await?;
    drop(_guard);
    get_memory(project_path, id).await?.ok_or_else(|| format!("Unknown memory: {id}"))
}

/// Delete a memory for good: its text is erased from the table and from
/// history; a content-free DELETE event remains.
pub async fn delete_memory(project_path: &str, id: i64) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let deleted = client
        .execute("DELETE FROM llmwiki_memories WHERE id = $1 AND project_key = $2", &[&id, &key])
        .await
        .map_err(|err| db("memory delete", err))?;
    if deleted > 0 {
        client
            .execute(
                "UPDATE llmwiki_memory_history SET old_content = NULL, new_content = NULL WHERE memory_id = $1 AND project_key = $2",
                &[&id, &key],
            )
            .await
            .map_err(|err| db("memory history erase", err))?;
        record(&client, &key, id, "DELETE", None, None, "user").await?;
    }
    Ok(deleted > 0)
}

/// Delete every memory in scope (all of the project when the scope is empty).
pub async fn delete_all(project_path: &str, scope: &MemoryScope) -> Result<u64, String> {
    crate::commands::conversation::delete_all(project_path, scope).await?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let ids: Vec<i64> = client
        .query(format!("DELETE FROM llmwiki_memories WHERE project_key = $1{filter} RETURNING id").as_str(), &refs)
        .await
        .map_err(|err| db("memory delete all", err))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    if !ids.is_empty() {
        client
            .execute("DELETE FROM llmwiki_memory_history WHERE project_key = $1 AND memory_id = ANY($2)", &[&key, &ids])
            .await
            .map_err(|err| db("memory history erase", err))?;
    }
    Ok(ids.len() as u64)
}

pub async fn memory_history(project_path: &str, id: i64) -> Result<Vec<MemoryHistoryEntry>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(
            "SELECT event, old_content, new_content, actor, to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_memory_history WHERE memory_id = $1 AND project_key = $2 ORDER BY at, id",
            &[&id, &project_key(project_path)],
        )
        .await
        .map_err(|err| db("memory history", err))?;
    Ok(rows
        .iter()
        .map(|row| MemoryHistoryEntry {
            event: row.get(0),
            old_content: row.get(1),
            new_content: row.get(2),
            actor: row.get(3),
            at: row.get(4),
        })
        .collect())
}

// ── Chat integration ────────────────────────────────────────────────────

/// "remember that …", "please remember …", "from now on …", "always …",
/// "never …": the user asks to keep something. Returns the statement.
pub fn explicit_memory_request(message: &str) -> Option<String> {
    let text = message.trim();
    let lower = text.to_lowercase();
    let prefixes = [
        "please remember that ",
        "please remember ",
        "remember that ",
        "remember: ",
        "remember ",
        "note that ",
        "keep in mind that ",
        "keep in mind ",
        "from now on, ",
        "from now on ",
    ];
    for prefix in prefixes {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let statement = text[text.len() - rest.len()..].trim().trim_end_matches(['.', '!']).trim();
            if statement.split_whitespace().count() >= 2 {
                let keep = if prefix.starts_with("from now on") { text.trim_end_matches(['.', '!']) } else { statement };
                return Some(keep.to_string());
            }
        }
    }
    for prefix in ["always ", "never "] {
        if lower.starts_with(prefix) && !lower.ends_with('?') && text.split_whitespace().count() >= 3 {
            return Some(text.trim_end_matches(['.', '!']).to_string());
        }
    }
    None
}

/// Kind for an explicit request: instructions about answers are preferences.
pub fn explicit_kind(statement: &str) -> &'static str {
    let lower = statement.to_lowercase();
    if ["always", "never", "from now on", "prefer", "answer", "reply", "respond", "cite", "format", "explain"]
        .iter()
        .any(|w| lower.contains(w))
    {
        "preference"
    } else {
        "fact"
    }
}

/// Memories to put in the agent prompt for this question: relevant ones
/// plus every preference (they apply to all answers).
pub async fn context_memories(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut out = search_with_client(&client, &key, query, scope, CONTEXT_MEMORIES, embedding, true).await?;
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let preferences = client
        .query(
            format!(
                "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL \
                 AND (expires_at IS NULL OR expires_at > now()) AND kind IN ('preference', 'procedure'){filter} \
                 ORDER BY updated_at DESC LIMIT 10"
            )
            .as_str(),
            &refs,
        )
        .await
        .map_err(|err| db("memory preferences", err))?;
    for row in preferences {
        let memory = row_to_memory(&row);
        if !out.iter().any(|m| m.id == memory.id) {
            out.push(memory);
        }
    }
    Ok(out)
}

/// Session memory: what was learned earlier in this conversation (newest
/// first), so it stays in view after the turns that taught it leave the
/// chat history window.
pub async fn session_memories(project_path: &str, scope: &MemoryScope, session_id: &str, limit: i64) -> Result<Vec<Memory>, String> {
    if session_id.trim().is_empty() {
        return Ok(Vec::new());
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 3, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key, &session_id];
    for p in &params {
        refs.push(p);
    }
    let limit = limit.clamp(1, 50);
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1 AND session_id = $2 AND valid_to IS NULL \
         AND (expires_at IS NULL OR expires_at > now()){filter} ORDER BY updated_at DESC LIMIT {limit}"
    );
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("session memory", err))?;
    Ok(rows.iter().map(row_to_memory).collect())
}

/// Prompt block for memories, with those from the current conversation
/// (session memory) listed first under their own heading.
pub fn memory_prompt_block_for_session(memories: &[Memory], session_id: &str) -> Option<String> {
    let (here, earlier): (Vec<Memory>, Vec<Memory>) = memories
        .iter()
        .cloned()
        .partition(|m| !session_id.is_empty() && m.session_id == session_id);
    let mut block = memory_prompt_block(&earlier).unwrap_or_default();
    if !here.is_empty() {
        let mut part = String::from("Learned earlier in this conversation (fallible, not evidence):\n");
        for memory in &here {
            part.push_str(&format!("- [{}] {}\n", memory.kind.replace('_', " "), memory.content));
        }
        block = if block.is_empty() { part } else { format!("{part}\n{block}") };
    }
    (!block.is_empty()).then_some(block)
}

/// Prompt block for memories. They are labelled as fallible context so the
/// model follows preferences without citing memory as evidence.
pub fn memory_prompt_block(memories: &[Memory]) -> Option<String> {
    if memories.is_empty() {
        return None;
    }
    let mut block = String::from(
        "User memory (fallible context from earlier conversations, not evidence; follow preferences and corrections, \
         never cite memory as a source, and if a memory conflicts with a document, say so and trust the document):\n",
    );
    for memory in memories {
        block.push_str(&format!("- [{}] {}\n", memory.kind.replace('_', " "), memory.content));
    }
    Some(block)
}

// ── Tauri commands (desktop and web bridge) ─────────────────────────────

fn local_scope() -> MemoryScope {
    MemoryScope::default()
}

#[tauri::command]
pub async fn memory_list(project_path: String, include_replaced: Option<bool>) -> Result<Vec<Memory>, String> {
    list_memories(&project_path, &local_scope(), 500, include_replaced.unwrap_or(false)).await
}

#[tauri::command]
pub async fn memory_add(project_path: String, content: String, kind: Option<String>) -> Result<MemoryEvent, String> {
    let embedding = crate::commands::source_index::stored_embedding_config();
    add_memory(
        &project_path,
        NewMemory { content, kind, origin: Some("user_stated".to_string()), ..Default::default() },
        embedding.as_ref(),
    )
    .await
}

#[tauri::command]
pub async fn memory_update(project_path: String, id: i64, content: String) -> Result<Memory, String> {
    let embedding = crate::commands::source_index::stored_embedding_config();
    update_memory(&project_path, id, &content, embedding.as_ref()).await
}

#[tauri::command]
pub async fn memory_delete(project_path: String, id: i64) -> Result<bool, String> {
    delete_memory(&project_path, id).await
}

#[tauri::command]
pub async fn memory_delete_all(project_path: String) -> Result<u64, String> {
    delete_all(&project_path, &local_scope()).await
}

#[tauri::command]
pub async fn memory_history_cmd(project_path: String, id: i64) -> Result<Vec<MemoryHistoryEntry>, String> {
    memory_history(&project_path, id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_requests_are_detected() {
        assert_eq!(explicit_memory_request("Remember that my exam is on 12 December.").as_deref(), Some("my exam is on 12 December"));
        assert_eq!(explicit_memory_request("please remember I study BA History").as_deref(), Some("I study BA History"));
        assert_eq!(explicit_memory_request("From now on, cite page numbers.").as_deref(), Some("From now on, cite page numbers"));
        assert_eq!(explicit_memory_request("Always answer in bullet points").as_deref(), Some("Always answer in bullet points"));
        assert_eq!(explicit_memory_request("Always?"), None);
        assert_eq!(explicit_memory_request("Do you remember the Mauryas?"), None);
        assert_eq!(explicit_memory_request("remember me"), None);
        assert_eq!(explicit_kind("From now on, cite page numbers"), "preference");
        assert_eq!(explicit_kind("my exam is on 12 December"), "fact");
    }

    #[test]
    fn extraction_reply_is_parsed_and_bad_ids_dropped() {
        let raw = "Sure: {\"memories\": [{\"text\": \"User prefers short answers\", \"kind\": \"preference\", \"replaces\": 2}, {\"text\": \"x\", \"replaces\": 9}, {\"text\": \" \"}]}";
        let items = parse_extracted(raw, 2).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].replaces, Some(2));
        assert_eq!(items[1].replaces, None, "number outside the list is ignored");
        assert!(parse_extracted("no json", 0).is_err());
        assert!(parse_extracted("{\"memories\": []}", 0).unwrap().is_empty());
    }

    #[test]
    fn helpers_normalize() {
        assert_eq!(normalize_kind(Some("Project Context")), "project_context");
        assert_eq!(normalize_kind(Some("weird")), "fact");
        assert_eq!(canonical("User prefers: page-citations!"), "user prefers page citations");
        assert_eq!(parse_expiry(Some("2026-12-31")).unwrap().as_deref(), Some("2026-12-31T23:59:59Z"));
        assert!(parse_expiry(Some("next week")).is_err());
        let prompt = extraction_prompt(&[ChatMessage { role: "user".into(), content: "hi".into() }], &[(55, "User is a student".into())]);
        assert!(prompt.contains("1: User is a student") && !prompt.contains("55"));
        let block = memory_prompt_block(&[]).is_none();
        assert!(block);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn memory_lifecycle_against_postgres() {
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let project = std::env::temp_dir().join(format!("llm-wiki-memory-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let asha = MemoryScope { user_id: "asha".into(), ..Default::default() };
        let ravi = MemoryScope { user_id: "ravi".into(), ..Default::default() };
        let add = |content: &str, scope: &MemoryScope, kind: &str| NewMemory {
            content: content.into(),
            kind: Some(kind.into()),
            scope: scope.clone(),
            ..Default::default()
        };

        let first = add_memory(&project, add("User prepares for the BA History exam in December", &asha, "project_context"), Some(&embedding)).await.unwrap();
        assert_eq!(first.event, "ADD");
        let again = add_memory(&project, add("user prepares for the BA history exam in December!", &asha, "fact"), Some(&embedding)).await.unwrap();
        assert_eq!((again.event.as_str(), again.id), ("UPDATE", first.id), "same words refresh, not duplicate");
        add_memory(&project, add("Always cite page numbers", &asha, "preference"), Some(&embedding)).await.unwrap();
        add_memory(&project, add("User works on the Agilitas MSA renewal", &ravi, "fact"), Some(&embedding)).await.unwrap();

        let found = search_memories(&project, "When is the history exam?", &asha, 5, Some(&embedding)).await.unwrap();
        assert_eq!(found.first().map(|m| m.id), Some(first.id));
        assert!(found.iter().all(|m| m.user_id == "asha"), "scope isolates users");
        let context = context_memories(&project, "Tell me about the Mauryas", &asha, Some(&embedding)).await.unwrap();
        assert!(context.iter().any(|m| m.content == "Always cite page numbers"), "preferences always apply");
        assert!(memory_prompt_block(&context).unwrap().contains("not evidence"));

        let edited = update_memory(&project, first.id, "User prepares for the BA History exam on 12 December", Some(&embedding)).await.unwrap();
        assert!(edited.content.contains("12 December"));
        let history = memory_history(&project, first.id).await.unwrap();
        assert_eq!(history.iter().map(|h| h.event.as_str()).collect::<Vec<_>>(), vec!["ADD", "CONFIRM", "UPDATE"]);

        // Replacement closes the old memory and keeps it listable.
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let newer = add_memory(&project, add("User's exam moved to 15 December", &asha, "fact"), Some(&embedding)).await.unwrap();
        close_memory(&client, &key, first.id, Some(newer.id), "user").await.unwrap();
        let active = list_memories(&project, &asha, 50, false).await.unwrap();
        assert!(active.iter().all(|m| m.id != first.id));
        let all = list_memories(&project, &asha, 50, true).await.unwrap();
        let closed = all.iter().find(|m| m.id == first.id).unwrap();
        assert_eq!(closed.replaced_by, Some(newer.id));
        assert!(closed.valid_to.is_some());

        // Expired memories are not retrieved.
        add_memory(&project, NewMemory { expires_at: Some("2020-01-01".into()), ..add("User has a library card valid until 2020", &asha, "fact") }, Some(&embedding)).await.unwrap();
        let library = search_memories(&project, "library card", &asha, 5, Some(&embedding)).await.unwrap();
        assert!(library.iter().all(|m| !m.content.contains("library card")), "{library:?}");

        // Delete erases the text from history too.
        assert!(delete_memory(&project, first.id).await.unwrap());
        let history = memory_history(&project, first.id).await.unwrap();
        assert!(history.iter().all(|h| h.old_content.is_none() && h.new_content.is_none()));
        assert_eq!(history.last().unwrap().event, "DELETE");
        assert!(delete_all(&project, &MemoryScope::default()).await.unwrap() >= 3);
        assert!(list_memories(&project, &MemoryScope::default(), 50, true).await.unwrap().is_empty());
        set_active_config(None);
    }
}
