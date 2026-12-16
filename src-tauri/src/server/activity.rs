//! Agent activity: what each agent did with memory, for observability.
//!
//! Every agent API call that reads or writes memory (remember, capture,
//! context, search, answer, update, forget, organisation memory) is logged
//! with who made it (key, key owner, organisation), for whom (`userId`, the
//! end user as the caller names them), from which agent, run, session and
//! conversation (`agentId`, `runId`, `sessionId`, `conversationId`, from the
//! body or the query), what was written or served (memory ids and text),
//! the status and how long it took.
//!
//! `GET /api/v1/agent/activity` lists it: organisation admins see their whole
//! organisation, anyone else the activity of their own keys. Filters:
//! `userId`, `agentId`, `runId`, `sessionId`, `conversationId`, `action`,
//! `keyId`, `before` (an id, for paging) and `limit` (default 100, at most 500).
//! A background capture's extraction results are joined in when they finish.
//!
//! `POST /api/v1/agent/activity/clear` (organisation admins, `memory:write`)
//! erases the memory agents keep about end users, across the organisation:
//! `{"all": true}`, `{"agentId": …}`, `{"userId": …}` or both: end users'
//! memory (what service keys wrote, `eu:{owner}:{userId}`): memories, kept
//! conversation messages, profiles and blocks. People's own memory is never
//! touched. The clear itself is logged; the activity log is kept.
//!
//! `GET /api/v1/agent/activity/conversation?id=…` (`memory:read`) exports one
//! conversation (by conversation or session id) the caller may see: the
//! messages kept from its captures, oldest first, as turns and as Markdown
//! ready to save to a wiki. Without kept messages, the logged text is used.
//!
//! Rows older than `LLM_WIKI_ACTIVITY_DAYS` (default 90) are removed;
//! `LLM_WIKI_ACTIVITY=off` turns logging off.

use serde_json::{json, Map, Value};

use crate::api_server::ApiResponse;
use crate::commands::source_index::active_client;
use crate::commands::tenancy::Identity;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_agent_activity (
    id              bigserial   PRIMARY KEY,
    at              timestamptz NOT NULL DEFAULT now(),
    org_id          text        NOT NULL DEFAULT '',
    owner_id        text        NOT NULL DEFAULT '',
    key_id          text        NOT NULL DEFAULT '',
    key_kind        text        NOT NULL DEFAULT '',
    project_id      text        NOT NULL DEFAULT '',
    action          text        NOT NULL,
    user_id         text        NOT NULL DEFAULT '',
    agent_id        text        NOT NULL DEFAULT '',
    run_id          text        NOT NULL DEFAULT '',
    session_id      text        NOT NULL DEFAULT '',
    conversation_id text        NOT NULL DEFAULT '',
    query           text        NOT NULL DEFAULT '',
    status          integer     NOT NULL DEFAULT 200,
    latency_ms      integer     NOT NULL DEFAULT 0,
    event_id        text        NOT NULL DEFAULT '',
    memory_ids      bigint[]    NOT NULL DEFAULT '{}',
    detail          jsonb       NOT NULL DEFAULT '{}'::jsonb
);
CREATE INDEX IF NOT EXISTS llmwiki_agent_activity_org ON llmwiki_agent_activity (org_id, id DESC);
CREATE INDEX IF NOT EXISTS llmwiki_agent_activity_owner ON llmwiki_agent_activity (owner_id, id DESC);
CREATE INDEX IF NOT EXISTS llmwiki_agent_activity_user ON llmwiki_agent_activity (org_id, user_id, id DESC);
CREATE INDEX IF NOT EXISTS llmwiki_agent_activity_conversation ON llmwiki_agent_activity (org_id, conversation_id) WHERE conversation_id <> '';
CREATE INDEX IF NOT EXISTS llmwiki_agent_activity_session ON llmwiki_agent_activity (org_id, session_id) WHERE session_id <> '';
"#;

/// Text kept per memory or query, so the log stays small.
const TEXT_CHARS: usize = 300;
/// Memories listed per row (ids are all kept).
const DETAIL_MEMORIES: usize = 20;

fn enabled() -> bool {
    !std::env::var("LLM_WIKI_ACTIVITY").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
}

fn keep_days() -> i32 {
    std::env::var("LLM_WIKI_ACTIVITY_DAYS").ok().and_then(|v| v.trim().parse().ok()).filter(|d| *d > 0).unwrap_or(90)
}

/// One logged call.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Activity {
    pub org_id: String,
    pub owner_id: String,
    pub key_id: String,
    pub key_kind: String,
    pub project_id: String,
    pub action: String,
    pub user_id: String,
    pub agent_id: String,
    pub run_id: String,
    pub session_id: String,
    pub conversation_id: String,
    pub query: String,
    pub status: i32,
    pub latency_ms: i32,
    pub event_id: String,
    pub memory_ids: Vec<i64>,
    pub detail: Value,
}

/// What a request does with memory; `None` for calls that are not logged
/// (knowledge, polling an event, reading one memory's history).
pub(crate) fn action(method: &tiny_http::Method, parts: &[&str], body: &Value) -> Option<&'static str> {
    use tiny_http::Method;
    let get = matches!(method, Method::Get | Method::Head);
    let delete = matches!(method, Method::Delete);
    let post = matches!(method, Method::Post);
    let write = matches!(method, Method::Put | Method::Patch);
    Some(match parts {
        ["projects", _, "memories"] if post => {
            if body.get("messages").and_then(Value::as_array).is_some_and(|m| !m.is_empty()) { "capture" } else { "remember" }
        }
        ["projects", _, "memories"] if get => "list",
        ["projects", _, "memories"] if delete => "forget",
        ["projects", _, "memories", "search"] => "search",
        ["projects", _, "memories", "answer"] => "answer",
        ["projects", _, "memories", "events", ..] => return None,
        ["projects", _, "memories", "blocks", ..] if !get => "blocks",
        ["projects", _, "memories", _, "history"] => return None,
        ["projects", _, "memories", _] if write => "update",
        ["projects", _, "memories", _] if delete => "delete",
        ["projects", _, "context"] => "context",
        ["projects", _, "episodes"] if post => "episode",
        ["org", "memories"] if post => "org_propose",
        ["org", "memories", "search"] => "org_search",
        ["org", "memories", _, "approve"] => "org_approve",
        ["org", "memories", _, "reject"] => "org_reject",
        ["activity", "clear"] if post => "clear",
        _ => return None,
    })
}

fn clip(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= TEXT_CHARS {
        return text.to_string();
    }
    format!("{}…", text.chars().take(TEXT_CHARS).collect::<String>())
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| super::percent_decode(&v.replace('+', " ")))
    })
}

/// An id from the body (top level, or in `metadata`) or the query string.
fn id_field(body: &Value, query: &str, name: &str) -> String {
    let from_body = body.get(name).or_else(|| body.get("metadata").and_then(|m| m.get(name)));
    match from_body {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => query_param(query, name).unwrap_or_default().trim().to_string(),
    }
}

fn memory_line(m: &Value) -> Option<(i64, Value)> {
    let id = m.get("id").and_then(Value::as_i64)?;
    let text = m.get("memory").or_else(|| m.get("content")).and_then(Value::as_str).unwrap_or_default();
    let mut line = Map::new();
    line.insert("id".into(), json!(id));
    line.insert("text".into(), json!(clip(text)));
    for key in ["event", "kind", "status"] {
        if let Some(v) = m.get(key).filter(|v| !v.is_null()) {
            line.insert(key.into(), v.clone());
        }
    }
    Some((id, Value::Object(line)))
}

/// Memory ids and short lines from a list of memories or write results.
fn memories_of(list: Option<&Value>) -> (Vec<i64>, Vec<Value>) {
    let mut ids = Vec::new();
    let mut lines = Vec::new();
    for m in list.and_then(Value::as_array).into_iter().flatten() {
        if let Some((id, line)) = memory_line(m) {
            ids.push(id);
            if lines.len() < DETAIL_MEMORIES {
                lines.push(line);
            }
        }
    }
    (ids, lines)
}

/// The log row for a finished call.
pub(crate) fn build(identity: &Identity, action: &str, parts: &[&str], query: &str, body: &Value, response: &ApiResponse, latency_ms: u128) -> Activity {
    let out = &response.body;
    let mut detail = Map::new();
    let mut memory_ids = Vec::new();
    let mut put_memories = |key: &str, list: Option<&Value>, detail: &mut Map<String, Value>| {
        let (ids, lines) = memories_of(list);
        if !lines.is_empty() {
            detail.insert(key.into(), Value::Array(lines));
        }
        memory_ids.extend(ids);
    };
    match action {
        "remember" | "capture" | "episode" | "org_propose" | "blocks" => {
            put_memories("written", out.get("results"), &mut detail);
            if let Some(messages) = body.get("messages").and_then(Value::as_array) {
                detail.insert("messages".into(), json!(messages.len()));
                let said = messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("user"));
                if let Some(text) = said.and_then(|m| m.get("content")).and_then(Value::as_str) {
                    detail.insert("said".into(), json!(clip(text)));
                }
                if let Some(reply) = messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("assistant")) {
                    if let Some(text) = reply.get("content").and_then(Value::as_str) {
                        detail.insert("reply".into(), json!(clip(text)));
                    }
                }
            } else if let Some(text) = body.get("content").and_then(Value::as_str) {
                detail.insert("said".into(), json!(clip(text)));
            }
            for flag in ["assistant", "async", "infer"] {
                if let Some(v) = body.get(flag).filter(|v| v.is_boolean()) {
                    detail.insert(flag.into(), v.clone());
                }
            }
        }
        "context" => {
            let result = out.get("result").unwrap_or(&Value::Null);
            put_memories("served", result.get("memories"), &mut detail);
            let count = |key: &str| result.get(key).and_then(Value::as_array).map_or(0, Vec::len);
            let commitments = result
                .get("memories")
                .and_then(Value::as_array)
                .map_or(0, |m| m.iter().filter(|m| m.get("kind").and_then(Value::as_str) == Some("commitment")).count());
            detail.insert(
                "counts".into(),
                json!({ "memories": count("memories"), "commitments": commitments, "messages": count("messages"), "facts": count("facts"), "passages": count("passages"), "blocks": count("blocks") }),
            );
            if let Some(tokens) = result.get("tokens") {
                detail.insert("tokens".into(), tokens.clone());
            }
        }
        "search" | "org_search" | "list" => {
            put_memories("served", out.get("memories").or_else(|| out.get("results")), &mut detail);
            if let Some(messages) = out.get("messages").and_then(Value::as_array) {
                detail.insert("messages".into(), json!(messages.len()));
            }
        }
        "answer" => {
            let result = out.get("result").unwrap_or(out);
            if let Some(answer) = result.get("answer").and_then(Value::as_str) {
                detail.insert("answer".into(), json!(clip(answer)));
            }
            put_memories("served", result.get("memories"), &mut detail);
        }
        _ => {
            for key in ["deleted", "id"] {
                if let Some(v) = out.get(key) {
                    detail.insert(key.into(), v.clone());
                }
            }
            // The memory in the path (`memories/{id}`, `org/memories/{id}/approve`).
            if let Some(id) = parts.iter().rev().take(2).find_map(|p| p.parse::<i64>().ok()) {
                memory_ids.push(id);
            }
        }
    }
    // An admin's clear: how much went.
    for key in ["deleted", "endUsers", "people", "projects", "activity"] {
        if let Some(n) = out.get(key).filter(|_| action == "clear") {
            detail.insert(key.into(), n.clone());
        }
    }
    if let Some(error) = out.get("error").and_then(Value::as_str) {
        detail.insert("error".into(), json!(clip(error)));
    }
    memory_ids.sort_unstable();
    memory_ids.dedup();
    let project_id = match parts {
        ["projects", id, ..] => super::percent_decode(id),
        _ => String::new(),
    };
    let key = identity.key.as_ref();
    Activity {
        org_id: identity.org.id.clone(),
        owner_id: identity.user.id.clone(),
        key_id: key.map(|k| k.id.clone()).unwrap_or_default(),
        key_kind: key.map(|k| k.kind.clone()).unwrap_or_else(|| "session".into()),
        project_id,
        action: action.to_string(),
        user_id: id_field(body, query, "userId"),
        agent_id: id_field(body, query, "agentId"),
        run_id: id_field(body, query, "runId"),
        session_id: id_field(body, query, "sessionId"),
        conversation_id: id_field(body, query, "conversationId"),
        query: body.get("query").and_then(Value::as_str).map(clip).or_else(|| query_param(query, "q").map(|q| clip(&q))).unwrap_or_default(),
        status: response.status as i32,
        latency_ms: latency_ms.min(i32::MAX as u128) as i32,
        event_id: out.get("eventId").and_then(Value::as_str).unwrap_or_default().to_string(),
        memory_ids,
        detail: Value::Object(detail),
    }
}

/// Log a finished agent API call, in the background (never slows or fails it).
pub(crate) fn record(identity: &Identity, method: &tiny_http::Method, parts: &[&str], query: &str, body: &[u8], response: &ApiResponse, latency_ms: u128) {
    if !enabled() {
        return;
    }
    let body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let Some(action) = action(method, parts, &body) else { return };
    let row = build(identity, action, parts, query, &body, response, latency_ms);
    tauri::async_runtime::spawn(async move {
        if let Err(err) = insert(&row).await {
            eprintln!("[Activity] not recorded: {err}");
        }
    });
}

async fn ensure_schema(client: &tokio_postgres::Client) -> Result<(), String> {
    crate::commands::source_index::ensure_once(client, "agent_activity", SCHEMA_SQL).await.map_err(|err| format!("activity schema: {err}"))
}

async fn insert(row: &Activity) -> Result<(), String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let id: i64 = client
        .query_one(
            "INSERT INTO llmwiki_agent_activity (org_id, owner_id, key_id, key_kind, project_id, action, user_id, agent_id, run_id, session_id, \
             conversation_id, query, status, latency_ms, event_id, memory_ids, detail) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17::text::jsonb) RETURNING id",
            &[
                &row.org_id, &row.owner_id, &row.key_id, &row.key_kind, &row.project_id, &row.action, &row.user_id, &row.agent_id, &row.run_id,
                &row.session_id, &row.conversation_id, &row.query, &row.status, &row.latency_ms, &row.event_id, &row.memory_ids,
                &row.detail.to_string(),
            ],
        )
        .await
        .map_err(|err| format!("activity insert: {err}"))?
        .get(0);
    // Now and then, drop rows past the retention period.
    if id % 500 == 0 {
        let days = keep_days();
        let _ = client.execute("DELETE FROM llmwiki_agent_activity WHERE at < now() - make_interval(days => $1)", &[&days]).await;
    }
    Ok(())
}

/// Filters for [`list`].
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Filter {
    pub user_id: String,
    pub agent_id: String,
    pub run_id: String,
    pub session_id: String,
    pub conversation_id: String,
    pub action: String,
    pub key_id: String,
    pub before: Option<i64>,
    pub limit: i64,
}

impl Filter {
    pub fn from_query(query: &str) -> Filter {
        let get = |name: &str| query_param(query, name).unwrap_or_default().trim().to_string();
        Filter {
            user_id: get("userId"),
            agent_id: get("agentId"),
            run_id: get("runId"),
            session_id: get("sessionId"),
            conversation_id: get("conversationId"),
            action: get("action"),
            key_id: get("keyId"),
            before: get("before").parse().ok(),
            limit: get("limit").parse().unwrap_or(100).clamp(1, 500),
        }
    }
}

/// Activity the caller may see, newest first: an organisation admin sees the
/// whole organisation, anyone else what their own keys did.
pub(crate) async fn list(identity: &Identity, admin: bool, filter: &Filter) -> Result<Vec<Value>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
    let mut sql = String::from(
        "SELECT a.id, a.at::text, a.owner_id, a.key_id, a.key_kind, a.project_id, a.action, a.user_id, a.agent_id, a.run_id, a.session_id, \
         a.conversation_id, a.query, a.status, a.latency_ms, a.event_id, a.memory_ids, a.detail::text, e.status, e.results::text \
         FROM llmwiki_agent_activity a LEFT JOIN llmwiki_memory_events e ON a.event_id <> '' AND e.id = a.event_id WHERE ",
    );
    if admin {
        params.push(Box::new(identity.org.id.clone()));
        sql.push_str("a.org_id = $1");
    } else {
        params.push(Box::new(identity.user.id.clone()));
        sql.push_str("a.owner_id = $1");
    }
    for (column, value) in [
        ("user_id", &filter.user_id),
        ("agent_id", &filter.agent_id),
        ("run_id", &filter.run_id),
        ("session_id", &filter.session_id),
        ("conversation_id", &filter.conversation_id),
        ("action", &filter.action),
        ("key_id", &filter.key_id),
    ] {
        if !value.is_empty() {
            params.push(Box::new(value.clone()));
            sql.push_str(&format!(" AND a.{column} = ${}", params.len()));
        }
    }
    if let Some(before) = filter.before {
        params.push(Box::new(before));
        sql.push_str(&format!(" AND a.id < ${}", params.len()));
    }
    sql.push_str(&format!(" ORDER BY a.id DESC LIMIT {}", filter.limit.clamp(1, 500)));
    // The events table exists once any async capture ran; join only then.
    let events = client
        .query_one("SELECT to_regclass('llmwiki_memory_events') IS NOT NULL", &[])
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false);
    if !events {
        sql = sql
            .replace("e.status, e.results::text", "NULL::text, NULL::text")
            .replace(" LEFT JOIN llmwiki_memory_events e ON a.event_id <> '' AND e.id = a.event_id", "");
    }
    let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params.iter().map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| format!("activity list: {err}"))?;
    Ok(rows
        .iter()
        .map(|r| {
            let mut detail: Value = serde_json::from_str(&r.get::<_, String>(17)).unwrap_or_else(|_| json!({}));
            // A background capture: what it extracted, once finished.
            if let Some(status) = r.get::<_, Option<String>>(18) {
                let results: Value = r.get::<_, Option<String>>(19).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
                let (_, lines) = memories_of(Some(&results));
                if let Some(map) = detail.as_object_mut() {
                    map.insert("extraction".into(), json!(status));
                    if !lines.is_empty() {
                        map.insert("written".into(), Value::Array(lines));
                    }
                }
            }
            json!({
                "id": r.get::<_, i64>(0),
                "at": r.get::<_, String>(1),
                "ownerId": r.get::<_, String>(2),
                "keyId": r.get::<_, String>(3),
                "keyKind": r.get::<_, String>(4),
                "projectId": r.get::<_, String>(5),
                "action": r.get::<_, String>(6),
                "userId": r.get::<_, String>(7),
                "agentId": r.get::<_, String>(8),
                "runId": r.get::<_, String>(9),
                "sessionId": r.get::<_, String>(10),
                "conversationId": r.get::<_, String>(11),
                "query": r.get::<_, String>(12),
                "status": r.get::<_, i32>(13),
                "latencyMs": r.get::<_, i32>(14),
                "eventId": r.get::<_, String>(15),
                "memoryIds": r.get::<_, Vec<i64>>(16),
                "detail": detail,
            })
        })
        .collect())
}

/// What an admin clears (see the module docs).
#[derive(Debug, Default, Clone, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Clear {
    pub user_id: String,
    pub agent_id: String,
    pub all: bool,
    /// Also the people's own memory (not only end users').
    pub people: bool,
    /// Also the matching rows of this activity log.
    pub activity: bool,
}

impl Clear {
    fn user(&self) -> &str {
        self.user_id.trim()
    }
    fn agent(&self) -> &str {
        self.agent_id.trim()
    }
    /// Nothing named and not `all`: refused, so a slip never erases everything.
    fn is_empty(&self) -> bool {
        self.user().is_empty() && self.agent().is_empty() && !self.all
    }
}

fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// The end-user ids a clear reaches, as stored, for the organisation's people
/// (`owners`): one user by the id agents send (or already stored), or every
/// end user of every owner. Returns (exact ids, LIKE patterns).
fn end_user_targets(clear: &Clear, owners: &[String]) -> (Vec<String>, Vec<String>) {
    let user = clear.user();
    if user.is_empty() {
        return (vec![], owners.iter().map(|o| format!("{}%", like_escape(&crate::commands::tenancy::end_user_id(o, "")))).collect());
    }
    let mut exact: Vec<String> = owners.iter().map(|o| crate::commands::tenancy::end_user_id(o, user)).collect();
    if owners.iter().any(|o| user.starts_with(&crate::commands::tenancy::end_user_id(o, ""))) {
        exact.push(user.to_string());
    }
    (exact, vec![])
}

/// The people's own user ids a clear reaches, when asked for (`people`).
fn people_targets(clear: &Clear, owners: &[String]) -> Vec<String> {
    if !clear.people {
        return vec![];
    }
    match clear.user() {
        "" => owners.to_vec(),
        user => owners.iter().filter(|o| o.as_str() == user).cloned().collect(),
    }
}

/// Erase agent memory about end users across the organisation; see the module docs.
pub(crate) async fn clear(org_id: &str, clear: &Clear) -> Result<Value, String> {
    if clear.is_empty() {
        return Err("Pass userId, agentId or all=true".into());
    }
    let client = active_client().await?;
    let owners: Vec<String> =
        client.query("SELECT id FROM llmwiki_users WHERE org_id = $1", &[&org_id]).await.map_err(|err| format!("clear: {err}"))?.iter().map(|r| r.get(0)).collect();
    if owners.is_empty() {
        return Ok(json!({ "deleted": 0, "endUsers": 0, "people": 0, "projects": 0, "activity": 0 }));
    }
    let (mut exact, patterns) = end_user_targets(clear, &owners);
    exact.extend(people_targets(clear, &owners));
    let agent = clear.agent().to_string();
    let mut tables = Vec::new();
    for table in ["llmwiki_memories", "llmwiki_conversation_messages", "llmwiki_memory_profiles", "llmwiki_memory_blocks"] {
        let exists: bool = client.query_one("SELECT to_regclass($1) IS NOT NULL", &[&table]).await.map(|r| r.get(0)).unwrap_or(false);
        if exists {
            tables.push(format!("SELECT project_key, user_id, agent_id FROM {table}"));
        }
    }
    tables.push("SELECT ''::text, ''::text, ''::text WHERE false".into());
    let sql = format!(
        "SELECT DISTINCT project_key, user_id FROM ({}) t \
         WHERE (user_id = ANY($1) OR user_id LIKE ANY($2)) AND ($3 = '' OR agent_id = $3) ORDER BY project_key, user_id",
        tables.join(" UNION ALL ")
    );
    let targets: Vec<(String, String)> =
        client.query(sql.as_str(), &[&exact, &patterns, &agent]).await.map_err(|err| format!("clear: {err}"))?.iter().map(|r| (r.get(0), r.get(1))).collect();
    let mut deleted = 0u64;
    let mut users = std::collections::BTreeSet::new();
    let mut projects = std::collections::BTreeSet::new();
    for (project, user_id) in &targets {
        let scope = crate::commands::memory::MemoryScope { user_id: user_id.clone(), agent_id: agent.clone(), run_id: String::new() };
        deleted += crate::commands::memory::delete_all(project, &scope).await?;
        users.insert(user_id.clone());
        projects.insert(project.clone());
    }
    let people = users.iter().filter(|u| owners.contains(*u)).count();
    let mut activity = 0u64;
    if clear.activity {
        ensure_schema(&client).await?;
        let user = clear.user().to_string();
        activity = client
            .execute(
                "DELETE FROM llmwiki_agent_activity WHERE org_id = $1 AND ($2 = '' OR user_id = $2) AND ($3 = '' OR agent_id = $3)",
                &[&org_id, &user, &agent],
            )
            .await
            .map_err(|err| format!("clear activity: {err}"))?;
    }
    Ok(json!({ "deleted": deleted, "endUsers": users.len() - people, "people": people, "projects": projects.len(), "activity": activity }))
}

/// `POST activity/clear`: organisation admins only.
pub(crate) fn clear_route(identity: &Identity, method: &tiny_http::Method, body: &[u8]) -> ApiResponse {
    if !matches!(method, tiny_http::Method::Post) {
        return crate::api_server::err(405, "Use POST");
    }
    if !super::agent_api::org_admin(identity) {
        return crate::api_server::err(403, "Only organisation admins can clear agent memory");
    }
    let request: Clear = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(e) => return crate::api_server::err(400, format!("Invalid body: {e}")),
    };
    if request.is_empty() {
        return crate::api_server::err(400, "Pass userId, agentId or all=true");
    }
    match tauri::async_runtime::block_on(clear(&identity.org.id, &request)) {
        Ok(mut out) => {
            out["ok"] = json!(true);
            crate::api_server::ok(out)
        }
        Err(e) => crate::api_server::err(500, e),
    }
}

/// One message of an exported conversation.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Turn {
    pub role: String,
    pub content: String,
    pub at: String,
    #[serde(rename = "agentId")]
    pub agent_id: String,
}

/// Where a logged call's messages were kept: the stored user id (end users of
/// a service key are `eu:{owner}:{userId}`, anyone else is the key's owner).
fn stored_user(owner: &str, key_kind: &str, user: &str) -> String {
    let user = user.trim();
    if key_kind != "service" || user.is_empty() || user == owner {
        owner.to_string()
    } else if user.starts_with(&crate::commands::tenancy::end_user_id(owner, "")) {
        user.to_string()
    } else {
        crate::commands::tenancy::end_user_id(owner, user)
    }
}

/// A conversation as Markdown: what it is, then each message in order.
pub(crate) fn conversation_markdown(id: &str, users: &[String], agents: &[String], turns: &[Turn], clipped: bool) -> String {
    let mut out = format!("# Conversation {id}\n\n");
    if !agents.is_empty() {
        out.push_str(&format!("- Agent: {}\n", agents.join(", ")));
    }
    if !users.is_empty() {
        out.push_str(&format!("- User: {}\n", users.join(", ")));
    }
    if let (Some(first), Some(last)) = (turns.first(), turns.last()) {
        out.push_str(&format!("- From {} to {}\n", first.at, last.at));
    }
    out.push_str(&format!("- Messages: {}\n", turns.len()));
    if clipped {
        out.push_str("- Note: rebuilt from the activity log; long messages are shortened.\n");
    }
    for turn in turns {
        let who = match turn.role.as_str() {
            "user" => "User".to_string(),
            "assistant" if turn.agent_id.is_empty() => "Agent".to_string(),
            "assistant" => format!("Agent ({})", turn.agent_id),
            other => other.to_string(),
        };
        out.push_str(&format!("\n## {who} · {}\n\n{}\n", turn.at, turn.content.trim()));
    }
    out
}

/// Export one conversation the caller may see; `None` when there is none.
pub(crate) async fn conversation(identity: &Identity, admin: bool, id: &str) -> Result<Option<Value>, String> {
    let id = id.trim();
    if id.is_empty() {
        return Ok(None);
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let (column, who) = if admin { ("org_id", identity.org.id.clone()) } else { ("owner_id", identity.user.id.clone()) };
    let rows = client
        .query(
            format!(
                "SELECT owner_id, key_kind, user_id, agent_id, session_id, action, at::text, detail::text FROM llmwiki_agent_activity \
                 WHERE {column} = $1 AND (conversation_id = $2 OR session_id = $2) ORDER BY id LIMIT 5000"
            )
            .as_str(),
            &[&who, &id],
        )
        .await
        .map_err(|err| format!("conversation: {err}"))?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut users: Vec<String> = Vec::new();
    let mut agents: Vec<String> = Vec::new();
    let mut scopes: Vec<(String, String, String)> = Vec::new();
    for r in &rows {
        let (owner, kind, user, agent, session): (String, String, String, String, String) = (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4));
        for (list, value) in [(&mut users, &user), (&mut agents, &agent)] {
            if !value.is_empty() && !list.contains(value) {
                list.push(value.clone());
            }
        }
        let scope = (stored_user(&owner, &kind, &user), agent, session);
        if !scope.2.is_empty() && !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    let mut kept: Vec<(String, i32, i64, Turn)> = Vec::new();
    let table: bool = client.query_one("SELECT to_regclass('llmwiki_conversation_messages') IS NOT NULL", &[]).await.map(|r| r.get(0)).unwrap_or(false);
    if table {
        for (user, agent, session) in &scopes {
            let messages = client
                .query(
                    "SELECT speaker, content, to_char(COALESCE(observed_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') || ' UTC', \
                     position, id, created_at::text FROM llmwiki_conversation_messages WHERE user_id = $1 AND agent_id = $2 AND session_id = $3",
                    &[user, agent, session],
                )
                .await
                .map_err(|err| format!("conversation messages: {err}"))?;
            for m in messages {
                let turn = Turn { role: m.get(0), content: m.get(1), at: m.get(2), agent_id: agent.clone() };
                kept.push((m.get(5), m.get(3), m.get(4), turn));
            }
        }
    }
    kept.sort_by(|a, b| (&a.0, a.1, a.2).cmp(&(&b.0, b.1, b.2)));
    let mut turns: Vec<Turn> = kept.into_iter().map(|(_, _, _, t)| t).collect();
    // Nothing kept (an older capture, or the messages were erased): the log's text.
    let clipped = turns.is_empty();
    if clipped {
        for r in &rows {
            let detail: Value = serde_json::from_str(&r.get::<_, String>(7)).unwrap_or(Value::Null);
            let (agent, at): (String, String) = (r.get(3), r.get(6));
            let at = at.chars().take(19).collect::<String>() + " UTC";
            for (role, key) in [("user", "said"), ("assistant", "reply")] {
                if let Some(text) = detail.get(key).and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                    turns.push(Turn { role: role.into(), content: text.to_string(), at: at.clone(), agent_id: agent.clone() });
                }
            }
        }
    }
    let markdown = conversation_markdown(id, &users, &agents, &turns, clipped);
    Ok(Some(json!({
        "id": id, "userIds": users, "agentIds": agents, "turns": turns,
        "source": if clipped { "activity" } else { "messages" }, "markdown": markdown,
    })))
}

/// `GET activity/conversation?id=…`.
pub(crate) fn conversation_route(identity: &Identity, method: &tiny_http::Method, query: &str) -> ApiResponse {
    if !matches!(method, tiny_http::Method::Get) {
        return crate::api_server::err(405, "Use GET");
    }
    let id = query_param(query, "id").or_else(|| query_param(query, "conversationId")).or_else(|| query_param(query, "sessionId")).unwrap_or_default();
    if id.trim().is_empty() {
        return crate::api_server::err(400, "Pass id (a conversation or session id)");
    }
    let admin = super::agent_api::org_admin(identity);
    match tauri::async_runtime::block_on(conversation(identity, admin, &id)) {
        Ok(Some(mut out)) => {
            out["ok"] = json!(true);
            crate::api_server::ok(out)
        }
        Ok(None) => crate::api_server::err(404, format!("No conversation {id} you can see")),
        Err(e) => crate::api_server::err(500, e),
    }
}

/// `GET activity`: see the module docs.
pub(crate) fn route(identity: &Identity, method: &tiny_http::Method, query: &str) -> ApiResponse {
    if !matches!(method, tiny_http::Method::Get) {
        return crate::api_server::err(405, "Use GET");
    }
    let admin = super::agent_api::org_admin(identity);
    let filter = Filter::from_query(query);
    match tauri::async_runtime::block_on(list(identity, admin, &filter)) {
        Ok(items) => {
            let next = (items.len() as i64 == filter.limit).then(|| items.last().and_then(|i| i.get("id").cloned())).flatten();
            crate::api_server::ok(json!({ "ok": true, "scope": if admin { "organisation" } else { "own keys" }, "activity": items, "next": next }))
        }
        Err(e) => crate::api_server::err(500, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_http::Method;

    #[test]
    fn actions_by_route() {
        let none = Value::Null;
        let msgs = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        assert_eq!(action(&Method::Post, &["projects", "p", "memories"], &msgs), Some("capture"));
        assert_eq!(action(&Method::Post, &["projects", "p", "memories"], &json!({ "content": "x" })), Some("remember"));
        assert_eq!(action(&Method::Post, &["projects", "p", "context"], &none), Some("context"));
        assert_eq!(action(&Method::Post, &["projects", "p", "memories", "search"], &none), Some("search"));
        assert_eq!(action(&Method::Patch, &["projects", "p", "memories", "7"], &none), Some("update"));
        assert_eq!(action(&Method::Delete, &["projects", "p", "memories"], &none), Some("forget"));
        assert_eq!(action(&Method::Post, &["org", "memories", "9", "approve"], &none), Some("org_approve"));
        assert_eq!(action(&Method::Get, &["projects", "p", "memories", "events", "evt_1"], &none), None, "polling is not logged");
        assert_eq!(action(&Method::Post, &["projects", "p", "sources", "search"], &none), None, "knowledge is not memory");
    }

    fn identity() -> Identity {
        use crate::commands::tenancy::{KeyGrant, Org, User};
        Identity {
            user: User { id: "u_owner".into(), org_id: "org_1".into(), email: "o@x".into(), name: "Owner".into(), role: "admin".into() },
            org: Org { id: "org_1".into(), name: "Acme".into() },
            workspaces: vec![],
            key: Some(KeyGrant { id: "key_1".into(), kind: "service".into(), scopes: Some(vec!["memory:read".into()]), project_ids: vec![] }),
        }
    }

    #[test]
    fn rows_carry_ids_and_what_was_written_or_served() {
        let id = identity();
        let body = json!({ "userId": "cus_1002", "agentId": "support-agent", "sessionId": "s1", "metadata": { "conversationId": "c9" },
            "messages": [{ "role": "user", "content": "Escalate please" }, { "role": "assistant", "content": "Ticket T2-1 opened." }], "assistant": true });
        let response = ApiResponse { status: 200, body: json!({ "ok": true, "results": [{ "id": 5, "event": "ADD", "memory": "Assistant opened ticket T2-1" }] }) };
        let row = build(&id, "capture", &["projects", "prj_1", "memories"], "", &body, &response, 42);
        assert_eq!((row.org_id.as_str(), row.owner_id.as_str(), row.key_id.as_str(), row.key_kind.as_str()), ("org_1", "u_owner", "key_1", "service"));
        assert_eq!((row.user_id.as_str(), row.agent_id.as_str(), row.session_id.as_str(), row.conversation_id.as_str()), ("cus_1002", "support-agent", "s1", "c9"));
        assert_eq!((row.project_id.as_str(), row.memory_ids.clone(), row.latency_ms), ("prj_1", vec![5], 42));
        assert_eq!(row.detail["written"][0]["text"], "Assistant opened ticket T2-1");
        assert_eq!((row.detail["said"].as_str(), row.detail["reply"].as_str()), (Some("Escalate please"), Some("Ticket T2-1 opened.")));

        let served = ApiResponse { status: 200, body: json!({ "ok": true, "result": { "tokens": 120, "memories": [
            { "id": 5, "kind": "commitment", "content": "Assistant opened ticket T2-1" }, { "id": 6, "kind": "fact", "content": "User ordered boots" }] } }) };
        let row = build(&id, "context", &["projects", "prj_1", "context"], "", &json!({ "userId": "cus_1002", "query": "status for boots" }), &served, 9);
        assert_eq!((row.query.as_str(), row.memory_ids.clone()), ("status for boots", vec![5, 6]));
        assert_eq!(row.detail["counts"]["commitments"], 1);

        let listed = build(&id, "list", &["projects", "prj_1", "memories"], "userId=cus%201&conversationId=c2", &Value::Null,
            &ApiResponse { status: 403, body: json!({ "ok": false, "error": "nope" }) }, 1);
        assert_eq!((listed.user_id.as_str(), listed.conversation_id.as_str(), listed.status), ("cus 1", "c2", 403));
        assert_eq!(listed.detail["error"], "nope");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn activity_is_logged_and_listed_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let mut owner = identity();
        let org = format!("org_test_{}", uuid::Uuid::new_v4().simple());
        owner.org.id = org.clone();
        let conversation = format!("conv_{}", uuid::Uuid::new_v4().simple());
        let ok = |body: Value| ApiResponse { status: 200, body };
        let body = json!({ "userId": "cus_1", "agentId": "bot", "conversationId": conversation, "content": "Prefers email" });
        insert(&build(&owner, "remember", &["projects", "p", "memories"], "", &body, &ok(json!({ "results": [{ "id": 1, "event": "ADD", "memory": "Prefers email" }] })), 3)).await.unwrap();
        let body = json!({ "userId": "cus_2", "agentId": "bot", "query": "status" });
        insert(&build(&owner, "context", &["projects", "p", "context"], "", &body, &ok(json!({ "result": { "memories": [] } })), 5)).await.unwrap();
        // Someone else in the organisation, with their own key.
        let mut other = owner.clone();
        other.user.id = "u_other".into();
        other.user.role = "member".into();
        insert(&build(&other, "search", &["projects", "p", "memories", "search"], "", &json!({ "userId": "x" }), &ok(json!({ "memories": [] })), 1)).await.unwrap();

        let all = list(&owner, true, &Filter { limit: 50, ..Default::default() }).await.unwrap();
        assert_eq!(all.iter().map(|a| a["action"].as_str().unwrap()).collect::<Vec<_>>(), vec!["search", "context", "remember"], "admin: the organisation, newest first");
        let mine = list(&other, false, &Filter { limit: 50, ..Default::default() }).await.unwrap();
        assert_eq!(mine.len(), 1, "a member sees only their own keys' activity");
        let one = list(&owner, true, &Filter { conversation_id: conversation.clone(), limit: 50, ..Default::default() }).await.unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!((one[0]["userId"].as_str(), one[0]["agentId"].as_str(), one[0]["memoryIds"][0].as_i64()), (Some("cus_1"), Some("bot"), Some(1)));
        assert_eq!(one[0]["detail"]["written"][0]["text"], "Prefers email");
        let client = active_client().await.unwrap();
        client.execute("DELETE FROM llmwiki_agent_activity WHERE org_id = $1", &[&org]).await.unwrap();
    }

    #[test]
    fn clear_reaches_only_end_users() {
        let owners = vec!["usr_a".to_string(), "usr_b".to_string()];
        let one = Clear { user_id: " cus_1 ".into(), ..Default::default() };
        assert_eq!(end_user_targets(&one, &owners), (vec!["eu:usr_a:cus_1".into(), "eu:usr_b:cus_1".into()], vec![]));
        let stored = Clear { user_id: "eu:usr_a:cus_1".into(), ..Default::default() };
        assert!(end_user_targets(&stored, &owners).0.contains(&"eu:usr_a:cus_1".to_string()), "a stored id works too");
        let all = Clear { all: true, ..Default::default() };
        assert_eq!(end_user_targets(&all, &owners), (vec![], vec!["eu:usr\\_a:%".into(), "eu:usr\\_b:%".into()]), "never the people themselves");
        assert!(people_targets(&all, &owners).is_empty(), "people only when asked");
        let everyone = Clear { all: true, people: true, ..Default::default() };
        assert_eq!(people_targets(&everyone, &owners), owners);
        let person = Clear { user_id: "usr_b".into(), people: true, ..Default::default() };
        assert_eq!(people_targets(&person, &owners), vec!["usr_b".to_string()]);
        let not_a_person = Clear { user_id: "cus_1".into(), people: true, ..Default::default() };
        assert!(people_targets(&not_a_person, &owners).is_empty());
        assert!(Clear::default().is_empty() && Clear { agent_id: "  ".into(), ..Default::default() }.is_empty(), "nothing named: refused");
        assert!(!Clear { agent_id: "bot".into(), ..Default::default() }.is_empty());
        let body = |v: Value| serde_json::to_vec(&v).unwrap();
        let mut member = identity();
        member.key = None;
        member.user.role = "member".into();
        assert_eq!(clear_route(&member, &Method::Post, &body(json!({ "all": true }))).status, 403);
        let mut admin = identity();
        admin.key = None;
        assert_eq!(clear_route(&admin, &Method::Post, &body(json!({}))).status, 400);
        assert_eq!(clear_route(&identity(), &Method::Post, &body(json!({ "all": true }))).status, 403, "a service key is never an admin");
        assert_eq!(action(&Method::Post, &["activity", "clear"], &Value::Null), Some("clear"));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn clear_erases_end_users_by_agent_and_user_against_postgres() {
        use crate::commands::memory::{add_memory, list_memories, MemoryScope, NewMemory};
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let client = active_client().await.unwrap();
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let (org, owner) = (format!("org_{tag}"), format!("usr_{tag}"));
        client.execute("INSERT INTO llmwiki_orgs (id, name) VALUES ($1, 'Test')", &[&org]).await.unwrap();
        client.execute("INSERT INTO llmwiki_users (id, org_id, email) VALUES ($1, $2, $3)", &[&owner, &org, &format!("{tag}@x")]).await.unwrap();
        let project = format!("/tmp/clear-{tag}");
        let scope = |user: &str, agent: &str| MemoryScope { user_id: user.into(), agent_id: agent.into(), run_id: String::new() };
        let add = |project: String, scope: MemoryScope, content: String| async move {
            let input: NewMemory = serde_json::from_value(json!({ "content": content })).unwrap();
            add_memory(&project, NewMemory { scope, ..input }, None).await
        };
        let eu = |u: &str| crate::commands::tenancy::end_user_id(&owner, u);
        for (user, agent) in [(eu("c1"), "support"), (eu("c1"), "sales"), (eu("c2"), "support"), (owner.clone(), "support")] {
            add(project.clone(), scope(&user, agent), format!("{user} {agent}")).await.unwrap();
        }
        let count = |user: String, agent: &'static str| {
            let project = project.clone();
            async move { list_memories(&project, &scope(&user, agent), 100, false).await.unwrap().len() }
        };
        let out = clear(&org, &Clear { agent_id: "support".into(), ..Default::default() }).await.unwrap();
        assert_eq!(out["deleted"], 2, "{out}");
        assert_eq!((count(eu("c1"), "sales").await, count(eu("c2"), "").await, count(owner.clone(), "").await), (1, 0, 1), "the person's own memory stays");
        clear(&org, &Clear { user_id: "c1".into(), ..Default::default() }).await.unwrap();
        assert_eq!(count(eu("c1"), "").await, 0);
        add(project.clone(), scope(&eu("c3"), "x"), "c3".into()).await.unwrap();
        assert_eq!(clear(&org, &Clear { all: true, ..Default::default() }).await.unwrap()["endUsers"], 1);
        assert_eq!(count(owner.clone(), "").await, 1, "all: still never the person");
        // Asked for: the person's memory of one agent, then everything and the log.
        add(project.clone(), scope(&owner, "notes"), "owner notes".into()).await.unwrap();
        let mut row = build(&identity(), "remember", &["projects", "p", "memories"], "", &json!({ "userId": "c9", "agentId": "support" }), &ApiResponse { status: 200, body: json!({}) }, 1);
        row.org_id = org.clone();
        insert(&row).await.unwrap();
        let out = clear(&org, &Clear { agent_id: "notes".into(), people: true, ..Default::default() }).await.unwrap();
        assert_eq!((out["people"].as_u64(), count(owner.clone(), "").await), (Some(1), 1), "{out}: only that agent's");
        let out = clear(&org, &Clear { all: true, people: true, activity: true, ..Default::default() }).await.unwrap();
        assert_eq!((out["activity"].as_u64(), count(owner.clone(), "").await), (Some(1), 0), "{out}");
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
        client.execute("DELETE FROM llmwiki_orgs WHERE id = $1", &[&org]).await.unwrap();
    }

    #[test]
    fn conversations_export_as_markdown() {
        assert_eq!(stored_user("usr_a", "service", "cus_1"), "eu:usr_a:cus_1");
        assert_eq!(stored_user("usr_a", "service", "eu:usr_a:cus_1"), "eu:usr_a:cus_1");
        assert_eq!(stored_user("usr_a", "personal", "cus_1"), "usr_a", "a personal key's messages are its owner's");
        assert_eq!(stored_user("usr_a", "service", ""), "usr_a");
        let turn = |role: &str, content: &str| Turn { role: role.into(), content: content.into(), at: "2026-12-16 12:00:00 UTC".into(), agent_id: "claude-code".into() };
        let md = conversation_markdown("c1", &["cus_1".into()], &["claude-code".into()], &[turn("user", "What changed?"), turn("assistant", " The clear panel. ")], false);
        assert!(md.starts_with("# Conversation c1\n"), "{md}");
        assert!(md.contains("- Agent: claude-code\n- User: cus_1\n"));
        assert!(md.contains("## User · 2026-12-16 12:00:00 UTC\n\nWhat changed?\n"));
        assert!(md.contains("## Agent (claude-code) · 2026-12-16 12:00:00 UTC\n\nThe clear panel.\n"));
        assert!(!md.contains("shortened"));
        assert!(conversation_markdown("c1", &[], &[], &[], true).contains("shortened"));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn conversation_exports_kept_messages_against_postgres() {
        use crate::commands::memory::{ChatMessage, MemoryScope};
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let tag = uuid::Uuid::new_v4().simple().to_string();
        let mut owner = identity();
        owner.org.id = format!("org_{tag}");
        owner.user.id = format!("usr_{tag}");
        let conv = format!("conv_{tag}");
        let project = format!("/tmp/export-{tag}");
        let scope = MemoryScope { user_id: stored_user(&owner.user.id, "service", "cus_9"), agent_id: "bot".into(), run_id: String::new() };
        let said = |role: &str, content: &str| ChatMessage { role: role.into(), content: content.into(), id: None };
        crate::commands::conversation::record(&project, &[said("user", "Where is my order?"), said("assistant", "It ships Friday.")], &scope, &conv, None, true, None)
            .await
            .unwrap();
        crate::commands::conversation::record(&project, &[said("user", "Thanks!"), said("assistant", "You're welcome.")], &scope, &conv, None, true, None).await.unwrap();
        let body = json!({ "userId": "cus_9", "agentId": "bot", "sessionId": conv, "conversationId": conv, "messages": [{ "role": "user", "content": "x" }] });
        insert(&build(&owner, "capture", &["projects", "p", "memories"], "", &body, &ApiResponse { status: 200, body: json!({}) }, 1)).await.unwrap();

        let out = conversation(&owner, true, &conv).await.unwrap().expect("found");
        let roles: Vec<&str> = out["turns"].as_array().unwrap().iter().map(|t| t["role"].as_str().unwrap()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user", "assistant"], "{out}");
        assert_eq!(out["source"], "messages");
        let md = out["markdown"].as_str().unwrap();
        assert!(md.find("Where is my order?").unwrap() < md.find("You're welcome.").unwrap(), "{md}");
        let mut stranger = owner.clone();
        stranger.user.id = "usr_other".into();
        assert!(conversation(&stranger, false, &conv).await.unwrap().is_none(), "not someone else's");

        let client = active_client().await.unwrap();
        client.execute("DELETE FROM llmwiki_agent_activity WHERE org_id = $1", &[&owner.org.id]).await.unwrap();
        crate::commands::conversation::delete_all(&project, &MemoryScope::default()).await.unwrap();
    }

    #[test]
    fn filters_and_text_are_bounded() {
        let f = Filter::from_query("userId=cus_1&limit=9999&before=40&action=context");
        assert_eq!((f.user_id.as_str(), f.limit, f.before, f.action.as_str()), ("cus_1", 500, Some(40), "context"));
        assert_eq!(Filter::from_query("").limit, 100);
        assert_eq!(clip(&"x".repeat(400)).chars().count(), TEXT_CHARS + 1);
    }
}
