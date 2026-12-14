//! `POST /api/v1/bridge` for the standalone server: runs the backend command
//! the web app asks for, as the signed-in user.
//!
//! - Every path must lie inside a workspace the user belongs to. Commands that
//!   change files or indexes need `owner` or `editor`.
//! - Model, embedding and search settings always come from the server, so
//!   keys never travel to or from the browser.
//! - Memory commands are scoped to the user.
//! - Desktop-only commands are refused with a clear message.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{block_on, events, ServerConfig};
use crate::commands::tenancy::{Identity, WorkspaceAccess};

pub(crate) struct Ctx<'a> {
    pub identity: &'a Identity,
    pub config: &'a ServerConfig,
}

pub(crate) fn parse<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|err| format!("invalid arguments: {err}"))
}

pub(crate) fn to_json<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|err| err.to_string())
}

/// Lexically normalised absolute path; `None` if it climbs out with `..`.
pub(crate) fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Some(out)
}

/// Values a path parameter can hold.
pub(crate) trait PathArg {
    fn each(&self) -> Vec<&str>;
}
impl PathArg for String {
    fn each(&self) -> Vec<&str> {
        vec![self.as_str()]
    }
}
impl PathArg for Option<String> {
    fn each(&self) -> Vec<&str> {
        self.as_deref().into_iter().collect()
    }
}
impl PathArg for Vec<String> {
    fn each(&self) -> Vec<&str> {
        self.iter().map(String::as_str).collect()
    }
}

impl<'a> Ctx<'a> {
    /// The workspace containing `path`, if the user belongs to it.
    pub fn workspace_for(&self, path: &Path) -> Option<&'a WorkspaceAccess> {
        let path = normalize(path)?;
        self.identity
            .workspaces
            .iter()
            .filter(|w| normalize(Path::new(&w.workspace.project_path)).is_some_and(|root| path.starts_with(&root)))
            .max_by_key(|w| w.workspace.project_path.len())
    }

    pub fn check_path(&self, path: &str, write: bool) -> Result<(), String> {
        let p = Path::new(path);
        if !p.is_absolute() {
            return Err(format!("Path must be absolute: {path}"));
        }
        let Some(access) = self.workspace_for(p) else {
            return Err(format!("No access to {path}"));
        };
        let personal = match normalize(p).map(|n| personal_area(&n.to_string_lossy(), &self.identity.user.id)) {
            Some(Personal::Others) => return Err(format!("No access to {path}")),
            Some(area) => area == Personal::Own,
            None => false,
        };
        // Viewers can't change the project, but their own chats are theirs.
        if write && access.role == "viewer" && !personal {
            return Err(format!("{} is read-only for you", access.workspace.name));
        }
        Ok(())
    }

    /// Point chat files at the signed-in person's own folder in every path
    /// argument (see [`personal_chat_path`]); refuse anyone else's.
    pub fn personalise_args(&self, args: &mut Value) -> Result<(), String> {
        let user = self.identity.user.id.clone();
        let mut visit = vec![args];
        while let Some(value) = visit.pop() {
            match value {
                Value::String(s) if s.starts_with('/') && s.contains("/.llm-wiki/") => {
                    if let Some(normal) = normalize(Path::new(s.as_str())) {
                        if personal_area(&normal.to_string_lossy(), &user) == Personal::Others {
                            return Err(format!("No access to {s}"));
                        }
                    }
                    if let Some(rewritten) = personal_chat_path(s, &user) {
                        self.adopt_shared_chats(&rewritten, &user);
                        *s = rewritten;
                    }
                }
                Value::Array(items) => visit.extend(items.iter_mut()),
                Value::Object(map) => visit.extend(map.values_mut()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Chats saved before they became personal sat in one shared folder per
    /// project. Its owner (an org admin, for org-wide ones) takes them over the
    /// first time they open its chats; nobody else sees them.
    fn adopt_shared_chats(&self, personal: &str, user: &str) {
        let marker = format!("/.llm-wiki/users/{user}/");
        let Some(idx) = personal.find(&marker) else { return };
        let project = Path::new(&personal[..idx]);
        let meta = project.join(".llm-wiki");
        let mine = meta.join("users").join(user);
        let legacy_index = meta.join("conversations.json");
        if mine.exists() || !legacy_index.is_file() {
            return;
        }
        let Some(access) = self.workspace_for(project) else { return };
        let heir = match access.workspace.owner_user_id.as_deref() {
            Some(owner) => owner == user,
            // Org-wide workspaces have no owner: an org admin takes them.
            None => access.role == "owner" || self.identity.user.role == "admin",
        };
        if !heir {
            return;
        }
        if std::fs::create_dir_all(mine.join("chats")).is_err() {
            return;
        }
        for name in ["conversations.json", "chat-preferences.json"] {
            let _ = std::fs::rename(meta.join(name), mine.join(name));
        }
        if let Ok(entries) = std::fs::read_dir(meta.join("chats")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && path.extension().is_some_and(|e| e == "json") {
                    let _ = std::fs::rename(&path, mine.join("chats").join(entry.file_name()));
                }
            }
        }
    }

    /// Check a command's path argument. Relative paths are allowed only for
    /// commands that join them to a checked `project_path`, and may not
    /// climb out with `..`.
    pub fn check_path_arg<T: PathArg>(&self, value: &T, write: bool, joined: bool, project: &str) -> Result<(), String> {
        for path in value.each() {
            if path.trim().is_empty() {
                continue;
            }
            let p = Path::new(path);
            if p.is_absolute() {
                self.check_path(path, write)?;
            } else if joined && !project.is_empty() {
                if p.components().any(|c| matches!(c, Component::ParentDir)) {
                    return Err(format!("Path may not contain '..': {path}"));
                }
                self.check_path(project, write)?;
            } else {
                return Err(format!("Path must be absolute: {path}"));
            }
        }
        Ok(())
    }

    pub fn embedding(&self) -> Result<crate::commands::search::SearchEmbeddingConfig, String> {
        self.config.embedding.clone().ok_or_else(|| "The server has no embedding model configured".to_string())
    }

    pub fn web_search(&self) -> Result<crate::agent::tools::WebSearchConfig, String> {
        self.config.web_search.clone().ok_or_else(|| "The server has no web search configured".to_string())
    }

    fn llm(&self) -> Result<crate::agent::provider::LlmConfig, String> {
        self.config.llm.clone().ok_or_else(|| "The server has no chat model configured".to_string())
    }

    fn memory_scope(&self) -> crate::commands::memory::MemoryScope {
        crate::commands::memory::MemoryScope { user_id: self.identity.user.id.clone(), ..Default::default() }
    }

    pub(crate) fn emitter(&self) -> impl Fn(&str, Value) + '_ {
        let user = self.identity.user.id.clone();
        move |event, payload| events::emit(&user, event, payload)
    }

    /// A project the user can open: a workspace root or a folder inside one,
    /// found by the id in `.llm-wiki/project.json`.
    fn project_by_id(&self, project_id: &str) -> Result<String, String> {
        for access in &self.identity.workspaces {
            let root = PathBuf::from(&access.workspace.project_path);
            let mut candidates = vec![root.clone()];
            if let Ok(entries) = std::fs::read_dir(&root) {
                candidates.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
            }
            for dir in candidates {
                if access.workspace.id == project_id || read_project_id(&dir).as_deref() == Some(project_id) {
                    return Ok(dir.to_string_lossy().to_string());
                }
            }
        }
        Err(format!("Unknown project: {project_id}"))
    }
}

/// Where a path falls relative to people's private chat folders
/// (`<project>/.llm-wiki/users/<user id>/`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Personal {
    /// Not in anyone's private folder.
    No,
    /// In the signed-in person's own folder.
    Own,
    /// The folder of all people, or someone else's.
    Others,
}

pub(crate) fn personal_area(path: &str, user: &str) -> Personal {
    let Some(idx) = path.find("/.llm-wiki/users") else { return Personal::No };
    let rest = &path[idx + "/.llm-wiki/users".len()..];
    if rest.is_empty() || rest == "/" {
        return Personal::Others;
    }
    let Some(rest) = rest.strip_prefix('/') else { return Personal::No };
    if rest.split('/').next() == Some(user) {
        Personal::Own
    } else {
        Personal::Others
    }
}

/// Each person's chats are their own. The app saves them in the project as
/// `.llm-wiki/conversations.json`, `.llm-wiki/chat-preferences.json` and
/// `.llm-wiki/chats/<id>.json`; on the server those live under
/// `.llm-wiki/users/<user id>/` instead. `None` for any other path.
pub(crate) fn personal_chat_path(path: &str, user: &str) -> Option<String> {
    let idx = path.find("/.llm-wiki/")?;
    let (project, rest) = (&path[..idx], &path[idx + "/.llm-wiki/".len()..]);
    let personal = matches!(rest.trim_end_matches('/'), "conversations.json" | "chat-preferences.json" | "chats")
        || rest.starts_with("chats/");
    personal.then(|| format!("{project}/.llm-wiki/users/{user}/{rest}"))
}

fn read_project_id(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join(".llm-wiki").join("project.json")).ok()?;
    serde_json::from_str::<Value>(&raw).ok()?.get("id")?.as_str().map(str::to_string)
}

impl<'a> Ctx<'a> {
    /// Project folders a command's arguments point into (absolute path
    /// values, and project ids), so the server can sync them.
    pub fn project_roots_in(&self, args: &Value) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut add = |root: &str| {
            let root = PathBuf::from(root);
            if !roots.contains(&root) {
                roots.push(root);
            }
        };
        let mut visit = vec![args];
        while let Some(value) = visit.pop() {
            match value {
                Value::String(s) if s.starts_with('/') => {
                    if let Some(access) = self.workspace_for(Path::new(s)) {
                        add(&access.workspace.project_path);
                    }
                }
                Value::Array(items) => visit.extend(items.iter()),
                Value::Object(map) => {
                    if let Some(Value::String(id)) = map.get("projectId") {
                        if let Ok(path) = self.project_by_id(id) {
                            if let Some(access) = self.workspace_for(Path::new(&path)) {
                                add(&access.workspace.project_path);
                            }
                        }
                    }
                    visit.extend(map.values());
                }
                _ => {}
            }
        }
        roots
    }
}

/// Commands after which project files may have changed.
pub(crate) fn changes_files(command: &str) -> bool {
    super::bridge_generated::WRITE_COMMANDS.contains(&command)
        || matches!(
            command,
            "write_file" | "write_file_atomic" | "write_file_base64" | "delete_file" | "create_directory" | "copy_file" | "copy_directory"
                | "create_project" | "agent_start_turn" | "agent_start_turn_stream" | "kg_build_source" | "source_index_images"
                | "rescan_project_files" | "retry_file_change_task" | "preprocess_file"
        )
}

const DESKTOP_ONLY: &[&str] = &[
    "claude_cli_spawn", "claude_cli_kill", "codex_cli_spawn", "codex_cli_kill", "open_project_folder",
    "open_path_in_project", "mcp_server_entry_path", "set_close_behavior", "anytxt_search",
];

pub(crate) fn dispatch(ctx: &Ctx, command: &str, args: &Value) -> Result<Value, String> {
    if let Some(result) = special(ctx, command, args) {
        return result;
    }
    if let Some(result) = super::bridge_generated::dispatch(ctx, command, args) {
        return result;
    }
    if DESKTOP_ONLY.contains(&command) {
        return Err(format!("{command} is only available in the desktop app"));
    }
    Err(format!("Unknown command: {command}"))
}

fn special(ctx: &Ctx, command: &str, args: &Value) -> Option<Result<Value, String>> {
    use crate::commands::memory;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Project {
        project_path: String,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ProjectId {
        #[serde(default)]
        project_id: String,
        #[serde(default)]
        project_path: Option<String>,
    }
    let project_path = |write: bool| -> Result<String, String> {
        let p: Project = parse(args)?;
        ctx.check_path(&p.project_path, write)?;
        Ok(p.project_path)
    };
    let resolve_project = |write: bool| -> Result<(String, String), String> {
        let p: ProjectId = parse(args)?;
        let path = match p.project_path.filter(|s| !s.trim().is_empty()) {
            Some(path) => path,
            None => ctx.project_by_id(&p.project_id)?,
        };
        ctx.check_path(&path, write)?;
        Ok((p.project_id, path))
    };
    Some((|| -> Result<Value, String> {
        match command {
            // Server-managed settings: the browser cannot change them.
            "source_index_set_config" | "set_proxy_env" | "api_server_reload_config" => Ok(Value::String("ok".into())),
            "source_index_test" => Ok(Value::String("Connected (managed by the server)".into())),
            "api_server_status" | "clip_server_status" => Ok(Value::String("stopped".into())),
            "claude_cli_detect" | "codex_cli_detect" => Ok(json!({ "available": false, "path": null, "version": null })),

            // Anyone who can read a project can rate its answers; owners
            // and editors read the ratings to improve the wiki.
            "submit_answer_feedback" => {
                #[derive(Deserialize)]
                struct A {
                    feedback: Value,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                let input: crate::commands::feedback::FeedbackInput =
                    serde_json::from_value(a.feedback).map_err(|err| format!("invalid feedback: {err}"))?;
                block_on(crate::commands::feedback::record(&path, &ctx.identity.user.id, input, ctx.config.embedding.as_ref()))?;
                Ok(Value::Null)
            }
            "list_answer_feedback" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    #[serde(default)]
                    limit: Option<i64>,
                    #[serde(default)]
                    only_negative: Option<bool>,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                to_json(block_on(crate::commands::feedback::list(&path, a.limit.unwrap_or(100), a.only_negative.unwrap_or(false)))?)
            }
            // The Evidence graph shows facts private to the signed-in person
            // (learned from their conversations) besides the shared ones.
            "kg_neighborhood" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    #[serde(default)]
                    query: Option<String>,
                    #[serde(default)]
                    entity_id: Option<i64>,
                    #[serde(default)]
                    limit: Option<i64>,
                    #[serde(default)]
                    include_history: Option<bool>,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                to_json(block_on(crate::commands::knowledge_graph::neighborhood(
                    &path,
                    a.query.as_deref(),
                    a.entity_id,
                    a.limit.unwrap_or(150),
                    a.include_history.unwrap_or(false),
                    &ctx.identity.user.id,
                ))?)
            }
            "memory_list" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    #[serde(default)]
                    include_replaced: Option<bool>,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                to_json(block_on(memory::list_memories(&path, &ctx.memory_scope(), 500, a.include_replaced.unwrap_or(false)))?)
            }
            // The Memory view's graph: the signed-in person's memories, the
            // entities they're linked to, and facts learned from their chats.
            "memory_conversation_graph" => {
                let path = project_path(false)?;
                to_json(block_on(crate::commands::memory_graph::conversation_graph(&path, &ctx.memory_scope(), &ctx.identity.user.id, 250))?)
            }
            "memory_add" => {
                #[derive(Deserialize)]
                struct A {
                    content: String,
                    #[serde(default)]
                    kind: Option<String>,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                let input = memory::NewMemory {
                    content: a.content,
                    kind: a.kind,
                    origin: Some("user_stated".into()),
                    scope: ctx.memory_scope(),
                    ..Default::default()
                };
                to_json(block_on(memory::add_memory(&path, input, ctx.config.embedding.as_ref()))?)
            }
            "memory_update" | "memory_delete" | "memory_history_cmd" => {
                #[derive(Deserialize)]
                struct A {
                    id: i64,
                    #[serde(default)]
                    content: String,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                // Only the user's own memories.
                match block_on(memory::get_memory(&path, a.id))? {
                    Some(m) if m.user_id == ctx.identity.user.id => {}
                    _ => return Err(format!("Unknown memory: {}", a.id)),
                }
                match command {
                    "memory_update" => to_json(block_on(memory::update_memory(&path, a.id, &a.content, ctx.config.embedding.as_ref()))?),
                    "memory_delete" => to_json(block_on(memory::delete_memory(&path, a.id))?),
                    _ => to_json(block_on(memory::memory_history(&path, a.id))?),
                }
            }
            "memory_delete_all" => {
                let path = project_path(false)?;
                to_json(block_on(memory::delete_all(&path, &ctx.memory_scope()))?)
            }
            "kg_health" | "kg_conflicts" | "kg_duplicates" => {
                use crate::commands::graph_quality as gq;
                #[derive(Deserialize)]
                struct A {
                    #[serde(default)]
                    check: bool,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                match command {
                    "kg_health" => to_json(block_on(gq::health(&path))?),
                    "kg_conflicts" => {
                        let checked = if a.check { Some(block_on(gq::check_conflicts(&path))?) } else { None };
                        Ok(serde_json::json!({ "checked": checked, "conflicts": block_on(gq::list_conflicts(&path, false))? }))
                    }
                    _ => Ok(serde_json::json!({ "candidates": block_on(gq::duplicate_candidates(&path, 100))?, "merges": block_on(gq::list_merges(&path))? })),
                }
            }
            "kg_resolve_conflict" | "kg_merge_entities" | "kg_unmerge" | "kg_keep_apart" | "kg_resolve_duplicates" => {
                use crate::commands::graph_quality as gq;
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    #[serde(default)]
                    conflict_id: i64,
                    #[serde(default)]
                    keep_fact: i64,
                    #[serde(default)]
                    keep: i64,
                    #[serde(default)]
                    merge: i64,
                    #[serde(default)]
                    reason: Option<String>,
                    #[serde(default)]
                    merge_id: i64,
                    #[serde(default)]
                    a: i64,
                    #[serde(default)]
                    b: i64,
                    #[serde(default)]
                    apply: bool,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                match command {
                    "kg_resolve_conflict" => to_json(block_on(gq::resolve_conflict(&path, a.conflict_id, a.keep_fact))?),
                    "kg_merge_entities" => to_json(block_on(gq::merge_entities(&path, a.keep, a.merge, a.reason.as_deref().unwrap_or(""), "manual"))?),
                    "kg_unmerge" => to_json(block_on(gq::unmerge(&path, a.merge_id))?),
                    "kg_keep_apart" => to_json(block_on(gq::keep_apart(&path, a.a, a.b, "kept apart by hand"))?),
                    _ => {
                        let llm = ctx.config.llm.clone().ok_or("The server has no chat model configured")?;
                        to_json(block_on(gq::resolve_duplicates(&path, &llm, a.apply, 20))?)
                    }
                }
            }
            "records_import_csv" | "records_remove_csv" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    source_path: String,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                ctx.check_path_arg(&a.source_path, true, true, &path)?;
                if command == "records_import_csv" {
                    to_json(block_on(crate::commands::csv_records::import_csv(&path, &a.source_path))?)
                } else {
                    to_json(block_on(crate::commands::csv_records::remove_csv(&path, &a.source_path))?)
                }
            }
            "connector_list" => {
                let path = project_path(false)?;
                to_json(block_on(super::connectors::list(&path))?)
            }
            "connector_catalog" => to_json(block_on(super::connectors::catalog())?),
            "data_overview" | "data_lineage" => {
                let path = project_path(false)?;
                if command == "data_overview" {
                    block_on(super::data_intel::overview(&path))
                } else {
                    block_on(super::data_intel::lineage(&path))
                }
            }
            "data_scan" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    connector_id: String,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::data_intel::scan(&path, &ctx.identity.user.id, &a.connector_id))
            }
            "data_interpret" => {
                #[derive(Deserialize, Default)]
                struct A {
                    #[serde(default)]
                    tables: Vec<String>,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::data_intel::interpret(&path, &ctx.llm()?, &a.tables))
            }
            "data_semantics_update" => {
                #[derive(Deserialize)]
                struct A {
                    connector: String,
                    table: String,
                    #[serde(default)]
                    column: String,
                    /// None verifies what is there.
                    #[serde(default)]
                    info: Option<Value>,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::data_intel::update_semantics(&path, &ctx.identity.user.id, &a.connector, &a.table, &a.column, a.info.as_ref()))?;
                Ok(serde_json::json!({ "ok": true }))
            }
            "data_ontology" => {
                let path = project_path(false)?;
                block_on(super::data_intel::ontology(&path))
            }
            "data_ontology_save" => {
                #[derive(Deserialize)]
                struct A {
                    model: super::data_intel::BusinessOntology,
                    #[serde(default)]
                    note: String,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::data_intel::save_draft(&path, &ctx.identity.user.id, &a.model, &a.note))
            }
            // The server's own MinerU PDF parser (server/mineru.rs).
            "mineru_server_status" => to_json(super::mineru::status()),
            // Neo4j copy of the graph (server/neo4j.rs). Cypher reads every
            // synced project, so only org admins of a one-organization install.
            "neo4j_status" => {
                let path = project_path(false)?;
                let can = ctx.identity.user.role == "admin" && block_on(super::neo4j::single_org())?;
                block_on(super::neo4j::status(&path, can))
            }
            "neo4j_set" => {
                #[derive(Deserialize)]
                struct A {
                    enabled: bool,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::neo4j::set_enabled(&path, &ctx.identity.user.org_id, &ctx.identity.user.id, a.enabled))
            }
            "neo4j_sync" => {
                let path = project_path(true)?;
                block_on(super::neo4j::sync_now(&path))
            }
            "neo4j_query" => {
                #[derive(Deserialize)]
                struct A {
                    cypher: String,
                    #[serde(default)]
                    params: Option<serde_json::Map<String, serde_json::Value>>,
                }
                let path = project_path(false)?;
                if ctx.identity.user.role != "admin" || !block_on(super::neo4j::single_org())? {
                    return Err("Cypher queries are for organization admins on a single-organization installation: Neo4j Community cannot limit what a query reads".into());
                }
                let a: A = parse(args)?;
                block_on(super::neo4j::query(&path, &a.cypher, a.params.as_ref()))
            }
            // Guessed foreign keys (server/data_keys.rs).
            "data_keys_infer" => {
                #[derive(Deserialize, Default)]
                struct A {
                    #[serde(default)]
                    ai: bool,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                let llm = if a.ai { Some(ctx.llm()?) } else { None };
                block_on(super::data_keys::infer(&path, llm.as_ref()))
            }
            "data_keys_review" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    connector: String,
                    table: String,
                    column: String,
                    ref_table: String,
                    status: String,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                to_json(block_on(super::data_keys::review(&path, &ctx.identity.user.id, &a.connector, &a.table, &a.column, &a.ref_table, &a.status))?)
            }
            "data_ontology_propose" => {
                let path = project_path(true)?;
                block_on(super::data_intel::propose(&path, &ctx.identity.user.id, &ctx.llm()?))
            }
            "data_ontology_approve" => {
                #[derive(Deserialize, Default)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    #[serde(default)]
                    rollback_to: Option<i32>,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::data_intel::approve(&path, &ctx.identity.user.id, a.rollback_to))
            }
            "data_ontology_discard" => {
                let path = project_path(true)?;
                Ok(serde_json::json!({ "discarded": block_on(super::data_intel::discard_draft(&path))? }))
            }
            "data_recommend" => {
                #[derive(Deserialize)]
                struct A {
                    question: String,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                block_on(super::data_intel::recommend(&path, &a.question, &ctx.llm()?))
            }
            "connector_probe" => {
                #[derive(Deserialize)]
                struct A {
                    probe: super::connectors::ProbeInput,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                let id = block_on(super::connectors::probe_create(&path, &ctx.identity.user.id, &a.probe))?;
                Ok(serde_json::json!({ "id": id }))
            }
            "connector_probe_result" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                block_on(super::connectors::probe_result(&a.id, &path))?.ok_or_else(|| format!("Unknown probe: {}", a.id))
            }
            "connector_save" => {
                #[derive(Deserialize)]
                struct A {
                    connector: super::connectors::ConnectorInput,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                to_json(block_on(super::connectors::save(&path, &ctx.identity.user.id, &a.connector))?)
            }
            "connector_delete" | "connector_run" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let path = project_path(true)?;
                let a: A = parse(args)?;
                if command == "connector_delete" {
                    to_json(block_on(super::connectors::delete(&a.id, &path))?)
                } else {
                    to_json(block_on(super::connectors::request_run(&a.id, &path))?)
                }
            }
            "memory_proposals" => {
                let path = project_path(false)?;
                to_json(block_on(memory::list_proposals(&path, &ctx.memory_scope(), 200))?)
            }
            "memory_approve" | "memory_reject" => {
                #[derive(Deserialize)]
                struct A {
                    id: i64,
                    #[serde(default)]
                    content: Option<String>,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                // Only the user's own proposals.
                match block_on(memory::get_memory(&path, a.id))? {
                    Some(m) if m.user_id == ctx.identity.user.id => {}
                    _ => return Err(format!("Unknown memory: {}", a.id)),
                }
                if command == "memory_approve" {
                    to_json(block_on(memory::approve_memory(&path, a.id, a.content.as_deref(), ctx.config.embedding.as_ref()))?)
                } else {
                    to_json(block_on(memory::reject_memory(&path, a.id))?)
                }
            }
            "memory_profile" => {
                #[derive(Deserialize)]
                struct A {
                    #[serde(default)]
                    refresh: Option<bool>,
                }
                let path = project_path(false)?;
                let a: A = parse(args)?;
                let llm = ctx.config.llm.clone();
                to_json(block_on(crate::commands::memory_profile::profile(&path, &ctx.memory_scope(), llm.as_ref(), a.refresh.unwrap_or(false)))?)
            }

            "agent_start_turn" | "agent_start_turn_stream" => {
                #[derive(Deserialize)]
                struct A {
                    request: crate::agent::AgentChatRequest,
                }
                let (project_id, path) = resolve_project(false)?;
                let a: A = parse(args)?;
                let stream = command == "agent_start_turn_stream";
                agent_turn(ctx, &project_id, &path, a.request, stream)
            }
            "agent_cancel_turn" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    session_id: String,
                    #[serde(default)]
                    run_id: Option<String>,
                }
                let (project_id, _) = resolve_project(false)?;
                let a: A = parse(args)?;
                Ok(Value::Bool(super::agents().cancels.cancel(&project_id, &a.session_id, a.run_id.as_deref())))
            }

            "kg_atlas" => {
                let path = project_path(false)?;
                to_json(block_on(crate::commands::knowledge_graph::load_atlas(&path, &ctx.identity.user.id))?)
            }
            "kg_arrange" => {
                let (_, path) = resolve_project(false)?;
                let client = crate::agent::provider::LlmClient::new(ctx.llm()?)?;
                to_json(block_on(crate::commands::knowledge_graph::arrange_atlas(&path, &client, &ctx.identity.user.id))?)
            }
            "kg_build" => {
                #[derive(Deserialize)]
                struct A {
                    #[serde(default)]
                    force: Option<bool>,
                }
                let (_, path) = resolve_project(true)?;
                let a: A = parse(args)?;
                crate::commands::knowledge_graph::start_project_build(path, ctx.llm()?, figure_step(ctx), a.force.unwrap_or(false))?;
                Ok(Value::Null)
            }
            "kg_build_source" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    source_path: String,
                }
                let (_, path) = resolve_project(true)?;
                let a: A = parse(args)?;
                ctx.check_path_arg(&a.source_path, true, true, &path)?;
                let figures = figure_step(ctx);
                to_json(block_on(crate::commands::knowledge_graph::enrich_source(&path, &a.source_path, &ctx.llm()?, figures.as_ref(), false))?)
            }
            "source_index_images" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    source_path: String,
                    #[serde(default)]
                    force: Option<bool>,
                }
                let (_, path) = resolve_project(true)?;
                let a: A = parse(args)?;
                ctx.check_path_arg(&a.source_path, true, true, &path)?;
                let vision = ctx.config.vision.clone().or_else(|| ctx.config.llm.clone()).ok_or("The server has no vision model configured")?;
                to_json(block_on(crate::commands::source_images::index_source_images(
                    &path, &a.source_path, &vision, &ctx.embedding()?, a.force.unwrap_or(false),
                ))?)
            }

            "rescan_project_files" | "start_project_file_watcher" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    #[serde(default)]
                    source_watch_config: Option<crate::commands::file_sync::SourceWatchConfig>,
                    #[serde(default)]
                    watch_roots_only: Option<bool>,
                }
                // Viewers cannot change the project: show its queue, change nothing.
                if let Err(read_only) = resolve_project(true) {
                    let (_, path) = resolve_project(false).map_err(|_| read_only)?;
                    let queue = crate::commands::file_sync::get_file_change_queue(path)?;
                    return Ok(json!({ "queue": queue, "changedTasks": [] }));
                }
                let (project_id, path) = resolve_project(true)?;
                let a: A = parse(args)?;
                let emit = ctx.emitter();
                to_json(crate::commands::file_sync::rescan_project_files_with(&emit, project_id, path, a.source_watch_config, a.watch_roots_only)?)
            }
            // Page history from durable storage (every saved version, by
            // whom); without it the local history commands below apply.
            "list_file_history" | "restore_file_history" if super::durable().is_some() => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    project_path: String,
                    file_path: String,
                    #[serde(default)]
                    entry_id: String,
                }
                let a: A = parse(args)?;
                let write = command == "restore_file_history";
                ctx.check_path(&a.project_path, write)?;
                ctx.check_path(&a.file_path, write)?;
                let st = super::durable().expect("checked");
                let access = ctx.workspace_for(Path::new(&a.file_path)).ok_or("No access")?;
                let root = PathBuf::from(&access.workspace.project_path);
                let rel = Path::new(&a.file_path)
                    .strip_prefix(&root)
                    .map_err(|_| "File is outside its project".to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                let root = root.canonicalize().unwrap_or(root);
                if write {
                    let version: i32 = a.entry_id.trim_start_matches('v').parse().map_err(|_| "Unknown history entry".to_string())?;
                    let bytes = block_on(st.version_bytes(&root, &rel, version))?;
                    let text = String::from_utf8(bytes).map_err(|_| "Only text files can be restored here".to_string())?;
                    std::fs::write(&a.file_path, &text).map_err(|e| format!("restore failed: {e}"))?;
                    return Ok(Value::String(text));
                }
                let versions = block_on(st.versions(&root, &rel))?;
                let names = block_on(people_names(versions.iter().map(|v| v.created_by.clone()).collect()))?;
                let mut entries = Vec::new();
                // Oldest first, like the desktop history.
                for v in versions.iter().rev() {
                    if v.deleted || v.size > 1_000_000 {
                        continue;
                    }
                    let Ok(bytes) = block_on(st.version_bytes(&root, &rel, v.version)) else { continue };
                    let Ok(content) = String::from_utf8(bytes) else { continue };
                    let millis = chrono::DateTime::parse_from_rfc3339(&v.created_at).map(|t| t.timestamp_millis()).unwrap_or(0);
                    entries.push(json!({
                        "id": format!("v{}", v.version),
                        "path": a.file_path,
                        "timestamp": millis,
                        "author": names.get(&v.created_by).cloned().unwrap_or_else(|| "someone".into()),
                        "tool": format!("version {}", v.version),
                        "content": content,
                    }));
                }
                Ok(Value::Array(entries))
            }
            "stop_project_file_watcher" => Ok(Value::Null),
            "retry_file_change_task" | "ignore_file_change_task" => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct A {
                    task_id: String,
                }
                let (project_id, path) = resolve_project(true)?;
                let a: A = parse(args)?;
                let emit = ctx.emitter();
                if command == "retry_file_change_task" {
                    to_json(crate::commands::file_sync::retry_file_change_task_with(&emit, project_id, path, a.task_id)?)
                } else {
                    to_json(crate::commands::file_sync::ignore_file_change_task_with(&emit, project_id, path, a.task_id)?)
                }
            }
            _ => Err(String::new()),
        }
    })())
    .filter(|r| !matches!(r, Err(e) if e.is_empty()))
}

/// Display names for user ids (name, else email).
async fn people_names(ids: Vec<String>) -> Result<std::collections::HashMap<String, String>, String> {
    let client = crate::commands::tenancy::schema_ready().await?;
    let rows = client
        .query("SELECT id, COALESCE(NULLIF(name, ''), email) FROM llmwiki_users WHERE id = ANY($1)", &[&ids])
        .await
        .map_err(|e| format!("people lookup failed: {e}"))?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

pub(crate) fn figure_step(ctx: &Ctx) -> Option<crate::commands::knowledge_graph::FigureStep> {
    if !ctx.config.figures {
        return None;
    }
    Some(crate::commands::knowledge_graph::FigureStep {
        vision: ctx.config.vision.clone().or_else(|| ctx.config.llm.clone())?,
        embedding: ctx.config.embedding.clone()?,
    })
}

/// Run one chat turn. Streaming turns return the session id at once and send
/// `agent-event` events to the user's queue, like the desktop app.
fn agent_turn(
    ctx: &Ctx,
    project_id: &str,
    project_path: &str,
    mut request: crate::agent::AgentChatRequest,
    stream: bool,
) -> Result<Value, String> {
    let agents = super::agents();
    if request.session_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
        request.session_id = Some(format!("web_{}", uuid::Uuid::new_v4()));
    }
    if request.run_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
        request.run_id = Some(format!("run_{}", uuid::Uuid::new_v4()));
    }
    // Memories belong to the signed-in user, never to whoever the request names.
    request.user_id = Some(ctx.identity.user.id.clone());
    let session_id = request.session_id.clone().unwrap_or_default();
    let run_id = request.run_id.clone().unwrap_or_default();
    if request.history.is_empty() && !request.history_explicit {
        request.history = agents
            .sessions
            .recent_messages(project_path, &session_id, 12)
            .into_iter()
            .map(|m| crate::agent::types::AgentConversationMessage { role: m.role, content: m.content })
            .collect();
    }
    let runtime = crate::agent::AgentRuntime::new(
        project_id.to_string(),
        project_path.to_string(),
        ctx.config.embedding.clone(),
        ctx.config.llm.clone(),
        ctx.config.web_search.clone(),
        None,
    );
    let cancellation = agents.cancels.start(project_id, &session_id, &run_id);
    let user = ctx.identity.user.id.clone();
    let (pid, path, sid, rid) = (project_id.to_string(), project_path.to_string(), session_id.clone(), run_id.clone());
    let message = request.message.clone();
    let persist = request.persist_session;
    let task = async move {
        let sink_user = user.clone();
        let (sink_sid, sink_rid) = (sid.clone(), rid.clone());
        let sink: crate::agent::runtime::AgentEventSink = Arc::new(move |event| {
            events::emit(&sink_user, "agent-event", json!({ "sessionId": sink_sid, "runId": sink_rid, "event": event }));
        });
        let result = runtime.run_once_with_cancel_and_events(request, Some(cancellation), Some(sink)).await;
        let agents = super::agents();
        agents.cancels.finish(&pid, &sid, &rid);
        match &result {
            Ok(response) if persist => agents.sessions.append_turn(&path, &pid, &response.session_id, &message, &response.message),
            Ok(_) => {}
            Err(err) => events::emit(&user, "agent-event", json!({ "sessionId": sid, "runId": rid, "event": { "type": "error", "message": err } })),
        }
        result
    };
    if stream {
        super::runtime().spawn(task);
        Ok(Value::String(session_id))
    } else {
        to_json(block_on(task)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::tenancy::{Org, User, Workspace};

    fn identity() -> Identity {
        let ws = |id: &str, kind: &str, path: &str, role: &str| WorkspaceAccess {
            workspace: Workspace {
                id: id.into(),
                org_id: "org".into(),
                name: id.into(),
                kind: kind.into(),
                owner_user_id: (kind == "personal").then(|| "u1".into()),
                project_path: path.into(),
            },
            role: role.into(),
        };
        Identity {
            user: User { id: "u1".into(), org_id: "org".into(), email: "a@b.c".into(), name: "A".into(), role: "member".into() },
            org: Org { id: "org".into(), name: "Org".into() },
            workspaces: vec![ws("home", "personal", "/data/users/u1", "owner"), ws("company", "shared", "/data/shared/company", "viewer")],
            key: None,
        }
    }

    #[test]
    fn paths_must_stay_inside_member_workspaces() {
        let id = identity();
        let config = ServerConfig::default();
        let ctx = Ctx { identity: &id, config: &config };
        assert!(ctx.check_path("/data/users/u1/wiki/a.md", true).is_ok());
        assert!(ctx.check_path("/data/shared/company/wiki/a.md", false).is_ok());
        assert!(ctx.check_path("/data/shared/company/wiki/a.md", true).unwrap_err().contains("read-only"));
        assert!(ctx.check_path("/data/users/u2/wiki/a.md", false).is_err(), "another user's folder");
        assert!(ctx.check_path("/data/users/u1/../u2/secret", false).is_err(), "no climbing out");
        assert!(ctx.check_path("/data/users/u10/x", false).is_err(), "prefix of a sibling folder");
        assert!(ctx.check_path("relative/path", false).is_err());
        assert!(ctx.check_path_arg(&"wiki/a.md".to_string(), true, true, "/data/users/u1").is_ok());
        assert!(ctx.check_path_arg(&"../u2/a.md".to_string(), true, true, "/data/users/u1").is_err());
        assert!(ctx.check_path_arg(&"wiki/a.md".to_string(), false, false, "").is_err(), "relative without a project");
        assert!(ctx.check_path_arg(&vec!["wiki/a.md".to_string(), "/etc/passwd".to_string()], false, true, "/data/users/u1").is_err());
        assert!(ctx.check_path_arg(&None::<String>, true, false, "").is_ok());
    }

    #[test]
    fn desktop_only_and_managed_commands() {
        let id = identity();
        let config = ServerConfig::default();
        let ctx = Ctx { identity: &id, config: &config };
        assert!(dispatch(&ctx, "claude_cli_spawn", &json!({})).unwrap_err().contains("desktop app"));
        assert_eq!(dispatch(&ctx, "source_index_set_config", &json!({"config": {"postgresUrl": "postgres://evil"}})).unwrap(), json!("ok"));
        assert!(dispatch(&ctx, "nope", &json!({})).unwrap_err().contains("Unknown command"));
        assert!(dispatch(&ctx, "read_file", &json!({"path": "/etc/passwd"})).unwrap_err().contains("No access"));
        assert!(dispatch(&ctx, "write_file", &json!({"path": "/data/shared/company/wiki/x.md", "contents": "x"})).unwrap_err().contains("read-only"));
        assert!(dispatch(&ctx, "embedding_fetch", &json!({"text": "x", "cfg": {"endpoint": "http://evil"}})).unwrap_err().contains("no embedding model"));
    }
}

#[cfg(test)]
mod personal_chat_tests {
    use super::*;

    #[test]
    fn chat_files_move_to_the_persons_folder() {
        let p = "/data/workspaces/shared/c/Company/.llm-wiki";
        assert_eq!(personal_chat_path(&format!("{p}/conversations.json"), "usr_a").unwrap(), format!("{p}/users/usr_a/conversations.json"));
        assert_eq!(personal_chat_path(&format!("{p}/chat-preferences.json"), "usr_a").unwrap(), format!("{p}/users/usr_a/chat-preferences.json"));
        assert_eq!(personal_chat_path(&format!("{p}/chats"), "usr_a").unwrap(), format!("{p}/users/usr_a/chats"));
        assert_eq!(personal_chat_path(&format!("{p}/chats/conv_1.json"), "usr_a").unwrap(), format!("{p}/users/usr_a/chats/conv_1.json"));
        assert!(personal_chat_path(&format!("{p}/review.json"), "usr_a").is_none());
        assert!(personal_chat_path(&format!("{p}/users/usr_a/chats/conv_1.json"), "usr_a").is_none());
        assert!(personal_chat_path("/data/Company/wiki/chats.md", "usr_a").is_none());
    }

    #[test]
    fn private_folders_are_only_their_owners() {
        let p = "/data/Company/.llm-wiki";
        assert_eq!(personal_area(&format!("{p}/users/usr_a/chats/c.json"), "usr_a"), Personal::Own);
        assert_eq!(personal_area(&format!("{p}/users/usr_b/chats/c.json"), "usr_a"), Personal::Others);
        assert_eq!(personal_area(&format!("{p}/users"), "usr_a"), Personal::Others);
        assert_eq!(personal_area(&format!("{p}/users/"), "usr_a"), Personal::Others);
        assert_eq!(personal_area(&format!("{p}/usersettings.json"), "usr_a"), Personal::No);
        assert_eq!(personal_area("/data/Company/wiki/a.md", "usr_a"), Personal::No);
    }
}
