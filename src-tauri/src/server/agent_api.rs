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

    fn memory_scope(&self, scope: MemoryScope) -> MemoryScope {
        MemoryScope { user_id: self.identity.user.id.clone(), ..scope }
    }

    fn check_memory(&self, project: &ProjectEntry, id: i64) -> Result<(), ApiResponse> {
        match super::block_on(crate::commands::memory::get_memory(&project.path, id)) {
            Ok(Some(memory)) if memory.user_id == self.identity.user.id => Ok(()),
            // The team's memory: whoever may edit the project may change it.
            Ok(Some(memory)) if memory.visibility == "shared" && self.check_write(project).is_ok() => Ok(()),
            Ok(_) => Err(crate::api_server::err(404, format!("Unknown memory: {id}"))),
            Err(e) => Err(crate::api_server::err(500, e)),
        }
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

    fn viewer(&self) -> String {
        self.identity.user.id.clone()
    }

    /// The signed-in person in their organisation; its admins manage org memory and teams.
    fn org_caller(&self, _user_id: &str) -> crate::commands::memory_org::OrgCaller {
        crate::commands::memory_org::OrgCaller::new(&self.identity.org.id, &self.identity.user.id, self.identity.user.role == "admin")
    }
}

/// Route `/api/v1/agent/<rest>`; `None` when nothing matches.
pub(crate) fn route(host: &ServerHost, method: &tiny_http::Method, rest: &str, query: &str, body: &[u8]) -> Option<ApiResponse> {
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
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
/// Settings → Connectors; see plans/in-app-connectors.md):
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

/// Data intelligence for agents and scripts (plans/data-intelligence.md):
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
