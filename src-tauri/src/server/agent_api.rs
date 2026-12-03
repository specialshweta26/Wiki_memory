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
}

/// Route `/api/v1/agent/<rest>`; `None` when nothing matches.
pub(crate) fn route(host: &ServerHost, method: &tiny_http::Method, rest: &str, query: &str, body: &[u8]) -> Option<ApiResponse> {
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    if let ["projects", project_id, ..] = parts.as_slice() {
        if let Ok(project) = host.resolve_project(project_id) {
            super::before_project(Path::new(&project.path), &host.identity.user.id);
        }
    }
    let body = String::from_utf8_lossy(body);
    crate::api_server::route_projects(host, method, &parts, query, &body)
}
