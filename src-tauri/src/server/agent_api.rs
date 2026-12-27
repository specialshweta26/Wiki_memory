//! `/api/v1/agent/…`: the same project API the desktop app serves to agents
//! (the llm-wiki MCP server and scripts), here for the signed-in person.
//!
//! Callers authenticate with their own `lwk_` key (or a browser session).
//! They see only projects they can open, write only where they are an owner
//! or editor, and their memories are always their own.

use std::path::Path;

use serde_json::Value;

use super::{bridge, ServerConfig};
use crate::api_server::{AgentRuntimeConfig, ApiHost, ApiResponse, ProjectEntry};
use crate::commands::memory::MemoryScope;
use crate::commands::tenancy::Identity;

pub(crate) struct ServerHost<'a> {
    pub identity: &'a Identity,
    pub config: &'a ServerConfig,
}

impl ServerHost<'_> {
    fn ctx(&self) -> bridge::Ctx<'_> {
        bridge::Ctx { identity: self.identity, config: self.config }
    }
}

fn read_project_id(dir: &str) -> Option<String> {
    let raw = std::fs::read_to_string(Path::new(dir).join(".llm-wiki").join("project.json")).ok()?;
    serde_json::from_str::<Value>(&raw).ok()?.get("id")?.as_str().map(str::to_string)
}

impl ApiHost for ServerHost<'_> {
    /// Every project the person can open; their personal workspace is
    /// "current".
    fn projects(&self) -> Vec<ProjectEntry> {
        let mut out: Vec<ProjectEntry> = Vec::new();
        for access in &self.identity.workspaces {
            let w = &access.workspace;
            if out.iter().any(|p| p.path == w.project_path) {
                continue;
            }
            out.push(ProjectEntry { id: w.id.clone(), name: w.name.clone(), path: w.project_path.clone(), current: w.kind == "personal" });
        }
        out
    }

    fn resolve_project(&self, project_id: &str) -> Result<ProjectEntry, String> {
        let wanted = super::percent_decode(project_id);
        let current = wanted.eq_ignore_ascii_case("current");
        self.projects()
            .into_iter()
            .find(|p| {
                p.id == wanted
                    || p.path.trim_end_matches('/') == wanted.trim_end_matches('/')
                    || (current && p.current)
                    || read_project_id(&p.path).as_deref() == Some(wanted.as_str())
            })
            .ok_or_else(|| format!("Unknown project: {wanted}"))
    }

    fn embedding(&self) -> Option<crate::commands::search::SearchEmbeddingConfig> {
        self.config.embedding.clone()
    }

    fn runtime_config(&self, _project_id: Option<&str>) -> AgentRuntimeConfig {
        AgentRuntimeConfig {
            embedding: self.config.embedding.clone(),
            llm: self.config.llm.clone(),
            web_search: self.config.web_search.clone(),
            anytxt: None,
        }
    }

    fn figure_step(&self, _project_id: &str) -> Option<crate::commands::knowledge_graph::FigureStep> {
        bridge::figure_step(&self.ctx())
    }

    fn rescan(&self, project: &ProjectEntry) -> Result<Value, String> {
        let ctx = self.ctx();
        let emit = ctx.emitter();
        let result = crate::commands::file_sync::rescan_project_files_with(&emit, project.id.clone(), project.path.clone(), None, None)?;
        serde_json::to_value(result).map_err(|e| e.to_string())
    }

    fn sessions(&self) -> &crate::agent::session::AgentSessionStore {
        &super::agents().sessions
    }

    fn cancels(&self) -> &crate::agent::cancel::AgentCancellationRegistry {
        &super::agents().cancels
    }

    fn acts_as_person(&self) -> bool {
        !self.identity.is_service_key() && !self.identity.is_scoped_key()
    }

    /// A personal key's memories are always its owner's. A service key acts
    /// for its product's end users: the `user_id` sent is honoured and kept
    /// apart per owner (`eu:{owner}:{user_id}`); without one, the owner's.
    fn memory_scope(&self, scope: MemoryScope) -> MemoryScope {
        let owner = &self.identity.user.id;
        let asked = scope.user_id.trim().to_string();
        let user_id = if !self.identity.is_service_key() || asked.is_empty() || asked == *owner {
            owner.clone()
        } else if asked.starts_with(&format!("eu:{owner}:")) {
            asked
        } else {
            crate::commands::tenancy::end_user_id(owner, &asked)
        };
        MemoryScope { user_id, ..scope }
    }

    fn check_memory(&self, project: &ProjectEntry, id: i64, named: &[String]) -> Result<(), ApiResponse> {
        let owner = &self.identity.user.id;
        let end_users = format!("eu:{owner}:");
        let unknown = || Err(crate::api_server::err(404, format!("Unknown memory: {id}")));
        let memory = match super::block_on(crate::commands::memory::get_memory(&project.path, id)) {
            Ok(Some(memory)) => memory,
            Ok(None) => return unknown(),
            Err(e) => return Err(crate::api_server::err(500, e)),
        };
        // A request for a named user reaches only what that user can see:
        // their own memories and the project's shared ones (not proposals).
        let theirs = |user: &String| self.memory_scope(MemoryScope { user_id: user.clone(), ..Default::default() }).user_id == memory.user_id;
        let shared = memory.visibility == "shared" && memory.status == "active";
        if !shared && !named.iter().all(theirs) {
            return unknown();
        }
        if memory.user_id == *owner
            // A service key may change any of its end users' memories.
            || (self.identity.is_service_key() && memory.user_id.starts_with(&end_users))
            // The team's memory: whoever may edit the project may change it.
            || (memory.visibility == "shared" && self.check_write(project).is_ok())
        {
            return Ok(());
        }
        unknown()
    }

    fn check_write(&self, project: &ProjectEntry) -> Result<(), String> {
        self.ctx().check_path(&project.path, true)
    }

    fn after_write(&self, project: &ProjectEntry) {
        super::after_write(Path::new(&project.path), &self.identity.user.id);
    }

    /// Ingest jobs for written records and delete jobs for removed ones,
    /// run by the ingest worker as the key's owner.
    fn queue_sync(&self, project: &ProjectEntry, outcome: &crate::commands::source_sync::SyncOutcome) -> Result<Value, String> {
        use super::jobs::{enqueue_kind, NewFile};
        let project_id = read_project_id(&project.path).unwrap_or_else(|| project.id.clone());
        let root = project.path.trim_end_matches('/');
        let files = |list: &[crate::commands::source_sync::QueuedSource]| -> Vec<NewFile> {
            list.iter()
                .map(|q| NewFile { source_path: format!("{root}/{}", q.path), folder_context: q.folder_context.clone() })
                .collect()
        };
        let user = &self.identity.user.id;
        let ingest = super::block_on(enqueue_kind(user, &project_id, &project.path, &files(&outcome.ingest), "ingest"))?;
        let delete = super::block_on(enqueue_kind(user, &project_id, &project.path, &files(&outcome.delete), "delete"))?;
        Ok(serde_json::json!({ "ingestJobs": ingest, "deleteJobs": delete }))
    }

    /// A service key speaks for its end users, so on its own it sees nothing
    /// private: not even its owner's facts.
    fn viewer(&self) -> String {
        if self.identity.is_service_key() {
            return crate::commands::tenancy::end_user_id(&self.identity.user.id, "");
        }
        self.identity.user.id.clone()
    }

    fn viewer_for(&self, user_id: &str) -> String {
        if self.identity.is_service_key() && !user_id.trim().is_empty() {
            return self.memory_scope(MemoryScope { user_id: user_id.to_string(), ..Default::default() }).user_id;
        }
        self.viewer()
    }

    /// A service key's chat is the named end user's. With no one named it is
    /// that session's alone: never the key owner's, nor shared between users.
    fn chat_user(&self, asked: &str, session_id: &str) -> Option<String> {
        if self.identity.is_service_key() && asked.trim().is_empty() {
            return Some(format!("{}session:{session_id}", self.viewer()));
        }
        Some(self.viewer_for(asked))
    }

    /// The signed-in person in their organisation; its admins manage org memory and teams.
    /// A service key's end user is an ordinary member: their org writes are
    /// proposals for an admin.
    fn org_caller(&self, user_id: &str) -> crate::commands::memory_org::OrgCaller {
        let owner = &self.identity.user.id;
        if self.identity.is_service_key() && user_id.starts_with(&format!("eu:{owner}:")) {
            return crate::commands::memory_org::OrgCaller::new(&self.identity.org.id, user_id, false);
        }
        crate::commands::memory_org::OrgCaller::new(&self.identity.org.id, owner, org_admin(self.identity))
    }
}

/// Whether the caller may act as an organisation admin on organisation
/// memory (approve, reject, write directly, manage teams). Only an admin in
/// the web app or with a full-access personal key: a service key or a key
/// with chosen scopes acts for agents and products, never as an admin, even
/// when an admin made it.
pub(crate) fn org_admin(identity: &Identity) -> bool {
    identity.user.role == "admin" && !identity.is_service_key() && !identity.is_scoped_key()
}

/// The scope a request needs (see `tenancy::SCOPES`); `None`: any key.
///
/// Memory routes (`memories`, `context`, `episodes`, `org`, `webhooks`) need
/// `memory:*`, everything else in a project `knowledge:*`. Reads are GETs and
/// the POSTs that only search or answer; anything else is a write.
pub(crate) fn required_scope(method: &tiny_http::Method, parts: &[&str]) -> Option<&'static str> {
    use tiny_http::Method;
    let get = matches!(method, Method::Get | Method::Head);
    let pick = |memory: bool, read: bool| -> &'static str {
        match (memory, read) {
            (true, true) => "memory:read",
            (true, false) => "memory:write",
            (false, true) => "knowledge:read",
            (false, false) => "knowledge:write",
        }
    };
    match parts {
        [] | ["projects"] | ["openapi.json"] => None,
        // What the caller's keys did with memory (all of it for an org admin).
        ["activity"] => Some("memory:read"),
        // An admin erasing agent memory about end users.
        ["activity", "clear"] => Some("memory:write"),
        ["activity", "conversation"] => Some("memory:read"),
        ["capture"] => Some("memory:write"),
        // Receiving changes reads memories; managing one's webhooks is part of that.
        ["webhooks", ..] => Some("memory:read"),
        ["connectors", "catalog"] => Some("knowledge:read"),
        ["org", rest @ ..] => Some(pick(true, get || matches!(rest, ["memories", "search"]))),
        ["projects", _, section, rest @ ..] => {
            let memory = matches!(*section, "memories" | "context" | "episodes");
            let read_post = match (*section, rest) {
                ("memories", ["search" | "answer"]) | ("context", []) => true,
                ("search", []) | ("sources", ["search"]) | ("kg", ["search"]) | ("records", ["query"]) | ("data", ["recommend"]) => true,
                ("chat", _) => true,
                _ => false,
            };
            Some(pick(memory, get || read_post))
        }
        _ => Some("knowledge:write"),
    }
}

/// Route `/api/v1/agent/<rest>`; `None` when nothing matches. Calls that
/// read or write memory are logged for observability (`activity`).
pub(crate) fn route(host: &ServerHost, method: &tiny_http::Method, rest: &str, query: &str, body: &[u8]) -> Option<ApiResponse> {
    let started = std::time::Instant::now();
    // `POST capture`: one turn from any tool, saved like a memories capture.
    let captured;
    let (rest, body) = if matches!(method, tiny_http::Method::Post) && rest.trim_matches('/') == "capture" {
        match capture_request(body) {
            Ok((path, converted)) => {
                captured = (path, converted);
                (captured.0.as_str(), captured.1.as_slice())
            }
            Err(e) => return Some(crate::api_server::err(400, e)),
        }
    } else {
        (rest, body)
    };
    let response = route_call(host, method, rest, query, body)?;
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    super::activity::record(host.identity, method, &parts, query, body, &response, started.elapsed().as_millis());
    Some(response)
}

/// `POST capture` from any tool (Claude Code, Cursor, Codex, ChatGPT, …):
/// `{client, conversationId, user, assistant, sessionId?, projectId?, userId?, agentId?}`
/// becomes a memories capture of that turn in the project (default the
/// caller's own), extracted in the background. The agent is the client name
/// unless `agentId` is given; the session defaults to the conversation.
pub(crate) fn capture_request(body: &[u8]) -> Result<(String, Vec<u8>), String> {
    let req: Value = serde_json::from_slice(body).map_err(|e| format!("Invalid JSON: {e}"))?;
    let text = |name: &str| req.get(name).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let (user, assistant) = (text("user"), text("assistant"));
    if user.is_empty() && assistant.is_empty() {
        return Err("Pass user and/or assistant: the turn's message and reply".into());
    }
    let client = text("client");
    let agent = [text("agentId"), client.clone()].into_iter().find(|a| !a.is_empty()).unwrap_or_else(|| "agent".into());
    let conversation = text("conversationId");
    let session = [text("sessionId"), conversation.clone()].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let project = [text("projectId"), text("project")].into_iter().find(|p| !p.is_empty()).unwrap_or_else(|| "current".into());
    let mut messages = Vec::new();
    if !user.is_empty() {
        messages.push(serde_json::json!({ "role": "user", "content": user }));
    }
    if !assistant.is_empty() {
        messages.push(serde_json::json!({ "role": "assistant", "content": assistant }));
    }
    let mut out = serde_json::json!({
        "messages": messages, "assistant": true, "async": true, "infer": true,
        "agentId": agent, "sessionId": session, "conversationId": conversation,
        "metadata": { "client": if client.is_empty() { agent.clone() } else { client } },
    });
    if !text("userId").is_empty() {
        out["userId"] = serde_json::json!(text("userId"));
    }
    if project.contains(['/', '?', '#', '%']) {
        return Err("projectId must be a project id".into());
    }
    Ok((format!("projects/{project}/memories"), out.to_string().into_bytes()))
}

/// Whether a memory request names a user the caller can't act for. Only a
/// service key acts for other users; a personal key or a signed-in person is
/// always themselves, so carrying on would read, change or erase the caller's
/// own memory in that user's name.
fn names_someone_else(identity: &Identity, parts: &[&str], query: &str, body: &[u8]) -> bool {
    let memory = matches!(parts, ["projects", _, "memories" | "context" | "episodes", ..] | ["org", ..]);
    if !memory || identity.is_service_key() {
        return false;
    }
    let own = |user: &str| {
        let user = user.trim();
        user.is_empty() || user == identity.user.id || user.eq_ignore_ascii_case(&identity.user.email)
    };
    let in_query = query.split('&').filter_map(|pair| pair.split_once('=')).any(|(k, v)| super::percent_decode(k) == "userId" && !own(&super::percent_decode(v)));
    let in_body = serde_json::from_slice::<Value>(body).ok().and_then(|b| b.get("userId").and_then(Value::as_str).map(|u| !own(u))).unwrap_or(false);
    in_query || in_body
}

fn route_call(host: &ServerHost, method: &tiny_http::Method, rest: &str, query: &str, body: &[u8]) -> Option<ApiResponse> {
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    if let Some(scope) = required_scope(method, &parts) {
        if !host.identity.allows(scope) {
            return Some(crate::api_server::err(403, format!("This API key lacks the '{scope}' scope")));
        }
    }
    if names_someone_else(host.identity, &parts, query, body) {
        return Some(crate::api_server::err(400, "This key acts only as its owner, so it can't use another userId. Use a service key for your product's users, or leave userId out"));
    }
    if let (tiny_http::Method::Get, ["openapi.json"]) = (method, parts.as_slice()) {
        return Some(crate::api_server::ok(super::openapi::spec()));
    }
    if let ["activity"] = parts.as_slice() {
        return Some(super::activity::route(host.identity, method, query));
    }
    if let ["activity", "conversation"] = parts.as_slice() {
        return Some(super::activity::conversation_route(host.identity, method, query));
    }
    if let ["activity", "clear"] = parts.as_slice() {
        return Some(super::activity::clear_route(host.identity, method, body));
    }
    if let ["webhooks", rest @ ..] = parts.as_slice() {
        return Some(webhooks_route(host, method, rest, body));
    }
    if let ["projects", project_id, ..] = parts.as_slice() {
        if let Ok(project) = host.resolve_project(project_id) {
            super::before_project(Path::new(&project.path), &host.identity.user.id);
        }
    }
    if let Some(response) = connectors_route(host, method, &parts, query, body) {
        return Some(response);
    }
    if let Some(response) = data_route(host, method, &parts, body) {
        return Some(response);
    }
    let body = String::from_utf8_lossy(body);
    crate::api_server::route_projects(host, method, &parts, query, &body)
}

/// Managed connectors for agents and scripts (the same operations as
/// Settings → Connectors:
///
/// - `GET  connectors/catalog`: kinds on offer, their fields, runner state
/// - `GET  projects/{id}/connectors`, `GET …/connectors/{cid}`
/// - `POST projects/{id}/connectors` {name, kind, config, secrets, mode,
///   scheduleMinutes, enabled, id?}: create or update
/// - `POST …/connectors/{cid}/run`, `DELETE …/connectors/{cid}`
/// - `POST …/connectors/probe` {kind, action: test|discover|browse, config,
///   secrets, connectorId?}; `?wait=60` answers when the runner has (up to 60 s),
///   else poll `GET …/connectors/probe/{probeId}`
fn connectors_route(host: &ServerHost, method: &tiny_http::Method, parts: &[&str], query: &str, body: &[u8]) -> Option<ApiResponse> {
    use super::connectors as con;
    use crate::api_server::{err, ok};
    use tiny_http::Method;
    let fail = |e: String| if e.starts_with("Unknown") { err(404, e) } else { err(400, e) };
    if let (Method::Get, ["connectors", "catalog"]) = (method, parts) {
        return Some(super::block_on(con::catalog()).map(ok).unwrap_or_else(fail));
    }
    let ["projects", project_id, "connectors", rest @ ..] = parts else { return None };
    let project = match host.resolve_project(project_id) {
        Ok(p) => p,
        Err(e) => return Some(err(404, e)),
    };
    let write = !matches!(method, Method::Get) || matches!(rest, ["probe", ..]);
    if write {
        if let Err(e) = host.check_write(&project) {
            return Some(err(403, e));
        }
    }
    let json_body = || serde_json::from_slice::<Value>(body).map_err(|e| format!("invalid JSON body: {e}"));
    let user = &host.identity.user.id;
    let path = project.path.as_str();
    let result: Result<Value, String> = match (method, rest) {
        (Method::Get, []) => super::block_on(con::list(path)).map(|list| serde_json::json!({ "connectors": list })),
        (Method::Post, []) => json_body()
            .and_then(|v| serde_json::from_value::<con::ConnectorInput>(v).map_err(|e| e.to_string()))
            .and_then(|input| super::block_on(con::save(path, user, &input)))
            .map(|c| serde_json::json!({ "connector": c })),
        (Method::Post, ["probe"]) => json_body()
            .and_then(|v| serde_json::from_value::<con::ProbeInput>(v).map_err(|e| e.to_string()))
            .and_then(|input| super::block_on(con::probe_create(path, user, &input)))
            .and_then(|id| {
                let wait: u64 = query.split('&').find_map(|kv| kv.strip_prefix("wait=")).and_then(|v| v.parse().ok()).unwrap_or(0).min(90);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
                loop {
                    let state = super::block_on(con::probe_result(&id, path))?.ok_or_else(|| format!("Unknown probe: {id}"))?;
                    let done = !matches!(state.get("status").and_then(Value::as_str), Some("pending" | "running"));
                    if done || std::time::Instant::now() >= deadline {
                        return Ok(state);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(400));
                }
            }),
        (Method::Get, ["probe", probe_id]) => super::block_on(con::probe_result(probe_id, path)).and_then(|r| r.ok_or_else(|| format!("Unknown probe: {probe_id}"))),
        (Method::Get, [id]) => super::block_on(con::get(id))
            .and_then(|c| c.filter(|c| c.project_path == path).ok_or_else(|| format!("Unknown connector: {id}")))
            .map(|c| serde_json::json!({ "connector": c })),
        (Method::Post, [id, "run"]) => super::block_on(con::request_run(id, path))
            .and_then(|found| if found { Ok(serde_json::json!({ "queued": true })) } else { Err(format!("Unknown connector: {id}")) }),
        (Method::Delete, [id]) => super::block_on(con::delete(id, path))
            .and_then(|found| if found { Ok(serde_json::json!({ "deleted": true })) } else { Err(format!("Unknown connector: {id}")) }),
        _ => return Some(err(404, "Not found")),
    };
    Some(result.map(ok).unwrap_or_else(fail))
}

/// Data intelligence for agents and scripts:
///
/// - `GET  projects/{id}/data` (catalog, semantics, changes, KPIs, ontology)
/// - `GET  …/data/lineage`, `GET …/data/ontology`
/// - `POST …/data/scan` {connectorId}, `POST …/data/interpret` {tables?}
/// - `POST …/data/semantics` {connector, table, column?, info?} (no info: verify)
/// - `POST …/data/ontology` {model, note} (save draft), `…/ontology/propose`,
///   `…/ontology/approve` {rollbackTo?}, `DELETE …/data/ontology/draft`
/// - `POST …/data/recommend` {question}
fn data_route(host: &ServerHost, method: &tiny_http::Method, parts: &[&str], body: &[u8]) -> Option<ApiResponse> {
    use super::data_intel as di;
    use crate::api_server::{err, ok};
    use tiny_http::Method;
    let ["projects", project_id, "data", rest @ ..] = parts else { return None };
    let project = match host.resolve_project(project_id) {
        Ok(p) => p,
        Err(e) => return Some(err(404, e)),
    };
    // Recommending reads; everything else that is not a GET changes the project.
    let write = !matches!(method, Method::Get) && rest != ["recommend"];
    if write {
        if let Err(e) = host.check_write(&project) {
            return Some(err(403, e));
        }
    }
    let path = project.path.as_str();
    let user = &host.identity.user.id;
    let input: Value = if body.is_empty() { Value::Null } else { serde_json::from_slice(body).unwrap_or(Value::Null) };
    let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let llm = || host.config.llm.clone().ok_or_else(|| "The server has no chat model configured".to_string());
    let result: Result<Value, String> = match (method, rest) {
        (Method::Get, []) => super::block_on(di::overview(path)),
        (Method::Get, ["lineage"]) => super::block_on(di::lineage(path)),
        (Method::Get, ["ontology"]) => super::block_on(di::ontology(path)),
        (Method::Post, ["scan"]) => super::block_on(di::scan(path, user, &text("connectorId"))),
        (Method::Post, ["interpret"]) => {
            let tables: Vec<String> = input.get("tables").and_then(|t| serde_json::from_value(t.clone()).ok()).unwrap_or_default();
            llm().and_then(|llm| super::block_on(di::interpret(path, &llm, &tables)))
        }
        (Method::Post, ["semantics"]) => super::block_on(di::update_semantics(path, user, &text("connector"), &text("table"), &text("column"), input.get("info").filter(|v| !v.is_null())))
            .map(|_| serde_json::json!({ "ok": true })),
        (Method::Post, ["ontology"]) => serde_json::from_value::<di::BusinessOntology>(input.get("model").cloned().unwrap_or(Value::Null))
            .map_err(|e| format!("model: {e}"))
            .and_then(|model| super::block_on(di::save_draft(path, user, &model, &text("note")))),
        (Method::Post, ["ontology", "propose"]) => llm().and_then(|llm| super::block_on(di::propose(path, user, &llm))),
        (Method::Post, ["ontology", "approve"]) => {
            let rollback = input.get("rollbackTo").and_then(Value::as_i64).map(|v| v as i32);
            super::block_on(di::approve(path, user, rollback))
        }
        (Method::Delete, ["ontology", "draft"]) => super::block_on(di::discard_draft(path)).map(|d| serde_json::json!({ "discarded": d })),
        (Method::Post, ["recommend"]) => llm().and_then(|llm| super::block_on(di::recommend(path, &text("question"), &llm))),
        _ => return Some(err(404, "Not found")),
    };
    Some(result.map(ok).unwrap_or_else(|e| if e.starts_with("Unknown") { err(404, e) } else { err(400, e) }))
}

/// Webhooks for memory changes (server/webhooks.rs):
///
/// - `GET  webhooks`: the caller's webhooks
/// - `POST webhooks` {url, projectId, events?, description?}: the secret is
///   in the answer, once
/// - `DELETE webhooks/{id}`, `POST webhooks/{id}/test` (sends a ping),
///   `POST webhooks/{id}/enable`, `POST webhooks/{id}/disable`
fn webhooks_route(host: &ServerHost, method: &tiny_http::Method, rest: &[&str], body: &[u8]) -> ApiResponse {
    use super::webhooks as wh;
    use crate::api_server::{err, ok};
    use tiny_http::Method;
    let user = &host.identity.user.id;
    let fail = |e: String| if e.starts_with("Unknown") { err(404, e) } else { err(400, e) };
    let found = |v: Option<Value>, id: &str| v.ok_or_else(|| format!("Unknown webhook: {id}"));
    let result: Result<Value, String> = match (method, rest) {
        (Method::Get, []) => super::block_on(wh::list(user)).map(|list| serde_json::json!({ "webhooks": list, "eventTypes": wh::EVENT_TYPES })),
        (Method::Post, []) => {
            let input: wh::WebhookInput = match serde_json::from_slice(body) {
                Ok(input) => input,
                Err(e) => return err(400, format!("invalid JSON body: {e}")),
            };
            let target = input.project_id.trim();
            let (project_id, project_key) = if target.eq_ignore_ascii_case("org") {
                ("org".to_string(), crate::commands::memory_org::store_key(&host.identity.org.id))
            } else {
                match host.resolve_project(if target.is_empty() { "current" } else { target }) {
                    Ok(p) => (p.id.clone(), crate::commands::source_index::project_key(&p.path)),
                    Err(e) => return err(404, e),
                }
            };
            super::block_on(wh::create(host.identity, &project_id, &project_key, &input))
                .map(|(webhook, secret)| serde_json::json!({ "webhook": webhook, "secret": secret }))
        }
        (Method::Delete, [id]) => super::block_on(wh::delete(user, id))
            .and_then(|done| if done { Ok(serde_json::json!({ "deleted": true })) } else { Err(format!("Unknown webhook: {id}")) }),
        (Method::Post, [id, "test"]) => super::block_on(wh::ping(user, id)).and_then(|v| found(v, id)),
        (Method::Post, [id, action @ ("enable" | "disable")]) => super::block_on(wh::set_active(user, id, *action == "enable"))
            .and_then(|w| found(w.map(|w| serde_json::json!({ "webhook": w })), id)),
        _ => return err(404, "Not found"),
    };
    result.map(ok).unwrap_or_else(fail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::tenancy::{KeyGrant, Org, User};

    fn admin(key: Option<KeyGrant>) -> Identity {
        Identity {
            user: User { id: "u1".into(), org_id: "o".into(), email: "a@b.c".into(), name: "A".into(), role: "admin".into() },
            org: Org { id: "o".into(), name: "O".into() },
            workspaces: vec![],
            key,
        }
    }

    fn grant(kind: &str, scopes: Option<Vec<&str>>) -> Option<KeyGrant> {
        Some(KeyGrant { id: "k".into(), kind: kind.into(), scopes: scopes.map(|s| s.into_iter().map(String::from).collect()), project_ids: vec![] })
    }

    #[test]
    fn only_sessions_and_full_access_keys_act_as_org_admin() {
        assert!(org_admin(&admin(None)), "signed-in admin");
        assert!(org_admin(&admin(grant("personal", None))), "an admin's full-access personal key");
        assert!(!org_admin(&admin(grant("service", Some(vec!["memory:read", "memory:write"])))), "a service key never approves");
        assert!(!org_admin(&admin(grant("personal", Some(vec!["memory:write"])))), "a key with chosen scopes never approves");
        let mut member = admin(None);
        member.user.role = "member".into();
        assert!(!org_admin(&member));
    }

    #[test]
    fn scopes_per_route() {
        use tiny_http::Method;
        assert_eq!(required_scope(&Method::Post, &["org", "memories", "7", "approve"]), Some("memory:write"));
        assert_eq!(required_scope(&Method::Get, &["org", "memories"]), Some("memory:read"));
        assert_eq!(required_scope(&Method::Post, &["projects", "p", "memories", "search"]), Some("memory:read"));
        assert_eq!(required_scope(&Method::Post, &["projects", "p", "sync", "sops"]), Some("knowledge:write"));
        assert_eq!(required_scope(&Method::Get, &["projects"]), None);
        assert_eq!(required_scope(&Method::Get, &["activity"]), Some("memory:read"));
    }

    fn identity(kind: &str) -> Identity {
        use crate::commands::tenancy::{KeyGrant, Org, User};
        Identity {
            user: User { id: "usr_a".into(), org_id: "org_1".into(), email: "a@x.example".into(), name: "A".into(), role: "admin".into() },
            org: Org { id: "org_1".into(), name: "Acme".into() },
            workspaces: vec![],
            key: (!kind.is_empty()).then(|| KeyGrant { id: "k".into(), kind: kind.into(), scopes: None, project_ids: vec![] }),
        }
    }

    #[test]
    fn only_a_service_key_acts_for_other_users() {
        let mem = ["projects", "p", "memories"];
        for kind in ["personal", ""] {
            let me = identity(kind);
            assert!(names_someone_else(&me, &mem, "userId=cus_1", b""), "an erase for cus_1 must not reach the owner");
            assert!(names_someone_else(&me, &mem, "userId=usr_a&user%49d=cus_1", b""), "every userId counts");
            assert!(names_someone_else(&me, &["projects", "p", "memories", "7"], "userId=cus_1", b""));
            assert!(names_someone_else(&me, &["projects", "p", "context"], "", br#"{"userId":"cus_1","query":"x"}"#));
            assert!(names_someone_else(&me, &["org", "memories"], "", br#"{"userId":"eu:usr_a:cus_1"}"#));
            assert!(!names_someone_else(&me, &mem, "userId=usr_a", b""));
            assert!(!names_someone_else(&me, &mem, "userId=A%40x.example&agentId=bot", b""));
            assert!(!names_someone_else(&me, &mem, "", b"{}"));
            assert!(!names_someone_else(&me, &["activity"], "userId=cus_1", b""), "filtering the log is not acting for someone");
        }
        assert!(!names_someone_else(&identity("service"), &mem, "userId=cus_1", b""));

        // Refused before any project or memory is touched.
        let config = super::super::ServerConfig::default();
        let me = identity("personal");
        let host = ServerHost { identity: &me, config: &config };
        let refused = route_call(&host, &tiny_http::Method::Delete, "projects/current/memories", "userId=cus_1", b"").unwrap();
        assert_eq!(refused.status, 400);
        assert!(refused.body["error"].as_str().unwrap().contains("service key"));
    }

    /// The two failures this guards against, through the real routes.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn owners_memories_and_private_facts_stay_theirs_against_postgres() {
        use crate::commands::memory::{add_memory, list_memories, NewMemory};
        use crate::commands::source_index::{active_client, project_key, set_active_config, SourceIndexConfig};
        use crate::commands::tenancy::{Workspace, WorkspaceAccess};
        use tiny_http::Method;
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = format!("/tmp/llm-wiki-owner-safety-{}", uuid::Uuid::new_v4().simple());
        let key = project_key(&project);
        let with_project = |kind: &str| {
            let mut who = identity(kind);
            who.workspaces = vec![WorkspaceAccess {
                workspace: Workspace { id: "ws_1".into(), org_id: "org_1".into(), name: "W".into(), kind: "shared".into(), owner_user_id: Some("usr_a".into()), project_path: project.clone() },
                role: "owner".into(),
            }];
            who
        };
        let config = super::super::ServerConfig::default();
        let owner_scope = MemoryScope { user_id: "usr_a".into(), ..Default::default() };
        add_memory(&project, NewMemory { content: "Owner's own note".into(), scope: owner_scope.clone(), ..Default::default() }, None).await.unwrap();
        let client = active_client().await.unwrap();
        crate::commands::knowledge_graph::ensure_schema(&client).await.unwrap();
        let entity: i64 = client
            .query_one("INSERT INTO llmwiki_kg_entities (project_key, name, canonical_key, entity_type, search_text) VALUES ($1, 'Northstar', 'northstar', 'organization', 'Northstar') RETURNING id", &[&key])
            .await.unwrap().get(0);
        for (fact, statement, acl) in [("a", "Northstar is quietly buying Acme", vec!["usr_a".to_string()]), ("b", "Northstar sells boots", vec![]), ("c", "Northstar owes Cy a refund", vec!["eu:usr_a:cy".to_string()])] {
            client.execute("INSERT INTO llmwiki_kg_facts (project_key, fact_key, subject_id, predicate, object_value, statement, acl) VALUES ($1,$2,$3,'does','x',$4,$5)", &[&key, &fact, &entity, &statement, &acl]).await.unwrap();
        }
        let call = |kind: &str, method: Method, rest: &str, query: &str, body: Value| {
            let who = with_project(kind);
            // The routes block; the server runs them off the async threads too.
            tokio::task::block_in_place(|| route_call(&ServerHost { identity: &who, config: &config }, &method, rest, query, body.to_string().as_bytes()).unwrap())
        };

        let erase = call("personal", Method::Delete, "projects/ws_1/memories", "userId=cy", Value::Null);
        assert_eq!(erase.status, 400);
        assert_eq!(list_memories(&project, &owner_scope, 10, false).await.unwrap().len(), 1, "the owner's memory survives");

        let seen = |kind: &str, rest: &str, user: &str| {
            let mut body = serde_json::json!({ "query": "Northstar" });
            if !user.is_empty() {
                body["userId"] = user.into();
            }
            let out = call(kind, Method::Post, rest, "", body);
            assert_eq!(out.status, 200, "{}", out.body);
            let text = out.body.to_string();
            (text.contains("buying Acme"), text.contains("sells boots"), text.contains("owes Cy"))
        };
        for rest in ["projects/ws_1/kg/search", "projects/ws_1/context"] {
            assert_eq!(seen("personal", rest, ""), (true, true, false), "{rest}: the owner sees their own");
            assert_eq!(seen("service", rest, "ben"), (false, true, false), "{rest}: another user sees only shared facts");
            assert_eq!(seen("service", rest, "cy"), (false, true, true), "{rest}: Cy sees Cy's");
        }
        assert_eq!(seen("service", "projects/ws_1/kg/search", ""), (false, true, false), "no one named: shared facts only");
        let around = call("service", Method::Get, "projects/ws_1/kg/neighborhood", "q=Northstar", Value::Null).body.to_string();
        assert!(around.contains("sells boots") && !around.contains("buying Acme"), "{around}");

        let erase = call("service", Method::Delete, "projects/ws_1/memories", "userId=cy", Value::Null);
        assert_eq!(erase.status, 200, "{}", erase.body);
        assert_eq!(list_memories(&project, &owner_scope, 10, false).await.unwrap().len(), 1);
        assert_eq!(seen("service", "projects/ws_1/kg/search", "cy"), (false, true, false), "Cy's private fact goes with Cy");
        assert_eq!(seen("personal", "projects/ws_1/kg/search", ""), (true, true, false), "and nobody else's");

        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
        // By prefix, so rows of a run that stopped half way go too.
        for table in ["llmwiki_kg_facts", "llmwiki_kg_entities", "llmwiki_memories"] {
            client.execute(&format!("DELETE FROM {table} WHERE project_key LIKE '/tmp/llm-wiki-owner-safety-%'"), &[]).await.unwrap();
        }
    }

    /// get, update, delete and history by id: the named user's own memory,
    /// someone else's, and no one named.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn single_memory_calls_honour_the_named_user_against_postgres() {
        use crate::commands::memory::{add_memory, get_memory, NewMemory};
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        use crate::commands::tenancy::{Workspace, WorkspaceAccess};
        use serde_json::json;
        use tiny_http::Method;
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = format!("/tmp/llm-wiki-named-user-{}", uuid::Uuid::new_v4().simple());
        let config = super::super::ServerConfig::default();
        let call_as = |kind: &str, role: &str, method: &Method, rest: &str, query: &str, body: Value| {
            let mut who = identity(kind);
            who.workspaces = vec![WorkspaceAccess {
                workspace: Workspace { id: "ws_1".into(), org_id: "org_1".into(), name: "W".into(), kind: "shared".into(), owner_user_id: Some("usr_a".into()), project_path: project.clone() },
                role: role.into(),
            }];
            let body = if body.is_null() { String::new() } else { body.to_string() };
            tokio::task::block_in_place(|| route_call(&ServerHost { identity: &who, config: &config }, method, rest, query, body.as_bytes()).unwrap())
        };
        let call = |method: &Method, rest: &str, query: &str, body: Value| call_as("service", "owner", method, rest, query, body);
        let mut n = 0;
        // A fresh memory each time (worded apart, so none is a duplicate).
        let mut add = |user: &str, visibility: &str, status: &str| {
            n += 1;
            let input = NewMemory {
                content: format!("Note {n} {}", uuid::Uuid::new_v4()),
                scope: MemoryScope { user_id: user.into(), ..Default::default() },
                visibility: Some(visibility.into()),
                status: Some(status.into()),
                ..Default::default()
            };
            let project = project.clone();
            async move { add_memory(&project, input, None).await.unwrap().id }
        };
        // The four calls, `userId` where each kind of request carries it.
        let calls = [
            ("get", Method::Get, ""),
            ("history", Method::Get, "/history"),
            ("update", Method::Patch, ""),
            ("delete", Method::Delete, ""),
        ];

        for (name, method, suffix) in &calls {
            let patch = *name == "update";
            let body = |user: Option<&str>| match (patch, user) {
                (true, Some(user)) => json!({ "content": "Edited", "userId": user }),
                (true, None) => json!({ "content": "Edited" }),
                (false, Some(user)) => json!({ "userId": user }),
                (false, None) => Value::Null,
            };
            let id = add("eu:usr_a:ana", "private", "active").await;
            let before = get_memory(&project, id).await.unwrap().unwrap().content;
            let path = format!("projects/ws_1/memories/{id}{suffix}");

            // The wrong user, in the query, the body, or either of the two.
            for (query, user) in [("userId=ben", None), ("", Some("ben")), ("userId=ana", Some("ben")), ("userId=ben", Some("ana")), ("userId=ben&userId=ana", None), ("user%49d=ben", None), ("userId=usr_a", None)] {
                let out = call(method, &path, query, body(user));
                assert_eq!(out.status, 404, "{name} {query:?} {user:?}: {}", out.body);
                assert_eq!(out.body["error"], format!("Unknown memory: {id}"), "{name}: the same answer as for no such memory");
            }
            assert_eq!(get_memory(&project, id).await.unwrap().unwrap().content, before, "{name}: untouched for the wrong user");
            let mut odd = body(None);
            if odd.is_null() {
                odd = json!({});
            }
            odd["userId"] = json!(7);
            assert_eq!(call(method, &path, "", odd).status, 400, "{name}: a userId that is no string is refused, not ignored");

            // The right user, by plain or stored id, and no user (or an empty one).
            for (query, user) in [("userId=ana", None), ("", Some("ana")), ("userId=eu%3Ausr_a%3Aana", None), ("", None), ("userId=", None)] {
                let id = add("eu:usr_a:ana", "private", "active").await;
                let out = call(method, &format!("projects/ws_1/memories/{id}{suffix}"), query, body(user));
                assert_eq!(out.status, 200, "{name} {query:?} {user:?}: {}", out.body);
                match *name {
                    "update" => assert_eq!(out.body["memory"]["content"], "Edited"),
                    "delete" => assert!(get_memory(&project, id).await.unwrap().is_none()),
                    "history" => assert_eq!(out.body["memoryId"], id),
                    _ => assert_eq!(out.body["memory"]["id"], id),
                }
                // "Edited" again would be a repeat of this one.
                crate::commands::memory::delete_memory(&project, id).await.unwrap();
            }

            // The key owner's own memory is not an end user's.
            let owners = add("usr_a", "private", "active").await;
            let path = format!("projects/ws_1/memories/{owners}{suffix}");
            assert_eq!(call(method, &path, "userId=ana", body(None)).status, 404, "{name}: the owner's, for an end user");
            assert_eq!(call(method, &path, "", body(None)).status, 200, "{name}: the owner's, no one named");

            // Shared memory is the project's, whoever is named; a proposal is
            // still its author's.
            let shared = add("eu:usr_a:ana", "shared", "active").await;
            assert_eq!(call(method, &format!("projects/ws_1/memories/{shared}{suffix}"), "userId=ben", body(None)).status, 200, "{name}: shared");
            let proposed = add("eu:usr_a:ana", "shared", "proposed").await;
            let path = format!("projects/ws_1/memories/{proposed}{suffix}");
            assert_eq!(call(method, &path, "userId=ben", body(None)).status, 404, "{name}: someone else's proposal");
            assert_eq!(call(method, &path, "userId=ana", body(None)).status, 200, "{name}: their own proposal");

            // A personal key still can't name anyone else, and works as before.
            let mine = add("usr_a", "private", "active").await;
            let path = format!("projects/ws_1/memories/{mine}{suffix}");
            assert_eq!(call_as("personal", "owner", method, &path, "userId=ana", body(None)).status, 400, "{name}");
            assert_eq!(call_as("personal", "owner", method, &path, "userId=usr_a", body(None)).status, 200, "{name}");
            crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
        }

        // promote, share, approve and reject check the named user the same way.
        for (action, status) in [("share", "active"), ("promote", "active"), ("approve", "proposed"), ("reject", "proposed")] {
            let body = |user: Option<&str>| {
                let mut body = json!({ "visibility": "org" });
                if let Some(user) = user {
                    body["userId"] = json!(user);
                }
                body
            };
            for (query, user) in [("userId=ben", None), ("", Some("ben")), ("userId=ana", Some("ben"))] {
                let id = add("eu:usr_a:ana", "private", status).await;
                let out = call(&Method::Post, &format!("projects/ws_1/memories/{id}/{action}"), query, body(user));
                assert_eq!(out.status, 404, "{action} {query:?} {user:?}: {}", out.body);
                let kept = get_memory(&project, id).await.unwrap().unwrap();
                assert_eq!((kept.status.as_str(), kept.valid_to), (status, None), "{action}: untouched");
            }
            for (query, user) in [("userId=ana", None), ("", Some("ana")), ("", None)] {
                let id = add("eu:usr_a:ana", "private", status).await;
                let out = call(&Method::Post, &format!("projects/ws_1/memories/{id}/{action}"), query, body(user));
                assert_eq!(out.status, 200, "{action} {query:?} {user:?}: {}", out.body);
            }
        }
        for action in ["approve", "reject"] {
            let id = add("eu:usr_a:ana", "shared", "proposed").await;
            let path = format!("projects/ws_1/memories/{id}/{action}");
            assert_eq!(call(&Method::Post, &path, "userId=ben", json!({})).status, 404, "{action}: someone else's shared proposal");
            assert_eq!(call_as("service", "viewer", &Method::Post, &path, "userId=ana", json!({})).status, 403, "{action}: still needs an editor");
            assert_eq!(call(&Method::Post, &path, "", json!({})).status, 200, "{action}: an editor, no one named");
        }
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();

        let client = crate::commands::source_index::active_client().await.unwrap();
        // The promoted copies live in the organisation's store.
        let org = crate::commands::memory_org::store_key("org_1");
        let ours = "project_key = $1 AND content ~ '^Note [0-9]+ [0-9a-f-]{36}$'";
        client
            .execute(&format!("DELETE FROM llmwiki_memory_history WHERE project_key = $1 AND memory_id IN (SELECT id FROM llmwiki_memories WHERE {ours})"), &[&org])
            .await
            .unwrap();
        client.execute(&format!("DELETE FROM llmwiki_memories WHERE {ours}"), &[&org]).await.unwrap();
        for table in ["llmwiki_memory_history", "llmwiki_memories"] {
            client.execute(&format!("DELETE FROM {table} WHERE project_key LIKE '%llm-wiki-named-user-%'"), &[]).await.unwrap();
        }
    }

    #[test]
    fn a_service_key_never_sees_as_its_owner() {
        let config = super::super::ServerConfig::default();
        let service = identity("service");
        let host = ServerHost { identity: &service, config: &config };
        assert_eq!(host.viewer(), "eu:usr_a:");
        assert_eq!(host.viewer_for(""), "eu:usr_a:");
        assert_eq!(host.viewer_for("cus_1"), "eu:usr_a:cus_1");
        assert_eq!(host.chat_user("cus_1", "s1").as_deref(), Some("eu:usr_a:cus_1"));
        assert_eq!(host.chat_user(" ", "s1").as_deref(), Some("eu:usr_a:session:s1"));
        let me = identity("personal");
        let host = ServerHost { identity: &me, config: &config };
        assert_eq!((host.viewer_for("cus_1"), host.chat_user("cus_1", "s")), ("usr_a".into(), Some("usr_a".into())));
    }

    #[test]
    fn capture_from_any_tool_becomes_a_memories_capture() {
        use tiny_http::Method;
        let body = serde_json::json!({ "client": "cursor", "conversationId": "c1", "user": " What changed? ", "assistant": "The clear panel." });
        let (path, out) = capture_request(body.to_string().as_bytes()).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(path, "projects/current/memories");
        assert_eq!((out["agentId"].as_str(), out["sessionId"].as_str(), out["conversationId"].as_str()), (Some("cursor"), Some("c1"), Some("c1")));
        assert_eq!(out["messages"][0]["content"], "What changed?");
        assert_eq!(out["messages"][1]["role"], "assistant");
        assert_eq!((out["assistant"].as_bool(), out["async"].as_bool(), out["metadata"]["client"].as_str()), (Some(true), Some(true), Some("cursor")));
        let named = serde_json::json!({ "client": "codex", "agentId": "my-bot", "projectId": "ws_1", "sessionId": "s", "assistant": "Done.", "userId": "cus_1" });
        let (path, out) = capture_request(named.to_string().as_bytes()).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((path.as_str(), out["agentId"].as_str(), out["userId"].as_str(), out["messages"].as_array().unwrap().len()), ("projects/ws_1/memories", Some("my-bot"), Some("cus_1"), 1));
        assert!(capture_request(b"{\"client\":\"x\"}").is_err(), "nothing to keep");
        assert!(capture_request(serde_json::json!({ "user": "x", "projectId": "../etc" }).to_string().as_bytes()).is_err());
        assert_eq!(required_scope(&Method::Post, &["activity", "clear"]), Some("memory:write"));
    }
}
