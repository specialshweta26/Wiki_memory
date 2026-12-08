use serde::Deserialize;
use serde_json::{json, Value};
use tauri::async_runtime::block_on;
use tauri::AppHandle;

use crate::commands::file_sync::SourceWatchConfig;
use crate::commands::search::SearchEmbeddingConfig;

pub fn handle(app: &AppHandle, body: &str) -> crate::api_server::ApiResponse {
    let request: BridgeRequest = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(err) => return crate::api_server::err(400, format!("Invalid JSON: {err}")),
    };
    match dispatch(app, &request.command, request.args.unwrap_or_else(|| json!({}))) {
        Ok(result) => crate::api_server::ok(json!({ "ok": true, "result": result })),
        Err(err) => crate::api_server::err(500, err),
    }
}

#[derive(Deserialize)]
struct BridgeRequest {
    command: String,
    args: Option<Value>,
}

fn dispatch(app: &AppHandle, command: &str, args: Value) -> Result<Value, String> {
    match command {
        "search_project" => {
            let args: SearchArgs = parse(&args)?;
            let result = block_on(crate::commands::search::search_project(
                args.project_path,
                args.query,
                args.top_k,
                args.include_content,
                args.query_embedding,
                args.embedding_config,
            ))?;
            to_json(result)
        }
        "rescan_project_files" | "start_project_file_watcher" => {
            let args: RescanArgs = parse(&args)?;
            let result = crate::commands::file_sync::rescan_project_files(
                app.clone(),
                args.project_id,
                args.project_path,
                args.source_watch_config,
                args.watch_roots_only,
            )?;
            to_json(result)
        }
        "stop_project_file_watcher" => Ok(Value::Null),
        "get_file_change_queue" => {
            let args: PathArgs = parse(&args)?;
            to_json(crate::commands::file_sync::get_file_change_queue(args.project_path)?)
        }
        "memory_list" => {
            let args: MemoryListArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory::memory_list(args.project_path, args.include_replaced))?)
        }
        "memory_conversation_graph" => {
            let args: PathArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory_graph::memory_conversation_graph(args.project_path))?)
        }
        "memory_add" => {
            let args: MemoryAddArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory::memory_add(args.project_path, args.content, args.kind))?)
        }
        "memory_update" => {
            let args: MemoryUpdateArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory::memory_update(args.project_path, args.id, args.content))?)
        }
        "memory_delete" => {
            let args: MemoryIdArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory::memory_delete(args.project_path, args.id))?)
        }
        "memory_delete_all" => {
            let args: PathArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory::memory_delete_all(args.project_path))?)
        }
        "memory_history_cmd" => {
            let args: MemoryIdArgs = parse(&args)?;
            to_json(block_on(crate::commands::memory::memory_history_cmd(args.project_path, args.id))?)
        }
        "source_index_status" => {
            let args: IndexStatusArgs = parse(&args)?;
            let result = block_on(crate::commands::source_index::source_index_status(
                args.project_path,
                args.embedding_model,
            ))?;
            to_json(result)
        }
        "source_index_project" => {
            let args: IndexProjectArgs = parse(&args)?;
            let result = block_on(crate::commands::source_index::source_index_project(
                args.project_path,
                args.cfg,
                args.force,
            ))?;
            to_json(result)
        }
        "source_index_document" => {
            let args: IndexDocumentArgs = parse(&args)?;
            let result = block_on(crate::commands::source_index::source_index_document(
                args.project_path,
                args.source_path,
                args.cfg,
                args.force,
            ))?;
            to_json(result)
        }
        "source_index_wiki_pages" => {
            let args: IndexWikiArgs = parse(&args)?;
            block_on(crate::commands::source_index::source_index_wiki_pages(
                args.project_path,
                args.paths,
                args.cfg,
            ))?;
            Ok(Value::Null)
        }
        "kg_status" => {
            let args: PathArgs = parse(&args)?;
            to_json(block_on(crate::commands::knowledge_graph::kg_status(args.project_path))?)
        }
        "kg_neighborhood" => {
            let args: NeighborhoodArgs = parse(&args)?;
            let result = block_on(crate::commands::knowledge_graph::kg_neighborhood(
                args.project_path,
                args.query,
                args.entity_id,
                args.limit,
                args.include_history,
            ))?;
            to_json(result)
        }
        "kg_build" => {
            let args: KgBuildArgs = parse(&args)?;
            block_on(crate::commands::knowledge_graph::kg_build(
                app.clone(),
                args.project_id,
                args.project_path,
                args.force,
            ))?;
            Ok(Value::Null)
        }
        "preprocess_file" => {
            let args: FileArgs = parse(&args)?;
            to_json(block_on(crate::commands::fs::preprocess_file(args.path))?)
        }
        "read_file_as_base64" => {
            let args: FileArgs = parse(&args)?;
            to_json(block_on(crate::commands::fs::read_file_as_base64(args.path))?)
        }
        "get_page_links" => {
            let args: PageArgs = parse(&args)?;
            to_json(block_on(crate::commands::search::get_page_links(
                args.project_path,
                args.file_path,
            ))?)
        }
        "agent_start_turn" => {
            let args: AgentArgs = parse(&args)?;
            let result = block_on(crate::run_agent_turn(
                app.clone(),
                args.project_id,
                args.project_path,
                args.request,
                args.llm_config,
            ))?;
            to_json(result)
        }
        "api_server_status" => Ok(json!(crate::api_server::get_api_status())),
        other => Err(format!(
            "{other} still runs in the desktop backend and is not bridged to the browser yet"
        )),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|err| err.to_string())
}

fn to_json<T: serde::Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|err| err.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchArgs {
    project_path: String,
    query: String,
    top_k: Option<usize>,
    include_content: Option<bool>,
    query_embedding: Option<Vec<f32>>,
    embedding_config: Option<SearchEmbeddingConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RescanArgs {
    project_id: String,
    project_path: String,
    source_watch_config: Option<SourceWatchConfig>,
    watch_roots_only: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathArgs {
    project_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageArgs {
    project_path: String,
    file_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexStatusArgs {
    project_path: String,
    embedding_model: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexProjectArgs {
    project_path: String,
    cfg: SearchEmbeddingConfig,
    force: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexDocumentArgs {
    project_path: String,
    source_path: String,
    cfg: SearchEmbeddingConfig,
    force: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexWikiArgs {
    project_path: String,
    paths: Vec<String>,
    cfg: SearchEmbeddingConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NeighborhoodArgs {
    project_path: String,
    query: Option<String>,
    entity_id: Option<i64>,
    limit: Option<i64>,
    include_history: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KgBuildArgs {
    project_id: String,
    project_path: String,
    force: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentArgs {
    project_id: String,
    project_path: Option<String>,
    request: crate::agent::AgentChatRequest,
    llm_config: Option<crate::agent::provider::LlmConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryListArgs {
    project_path: String,
    include_replaced: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryAddArgs {
    project_path: String,
    content: String,
    kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryUpdateArgs {
    project_path: String,
    id: i64,
    content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryIdArgs {
    project_path: String,
    id: i64,
}
