//! `llm-wiki-server`: the web app's backend without the desktop app.
//!
//! Routes (all JSON unless noted):
//! - `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`, `GET /api/v1/auth/me`,
//!   `POST /api/v1/auth/password`
//! - `POST /api/v1/bridge`: backend commands (see `bridge.rs`)
//! - `GET /api/v1/events?after=N`: long-poll for events (chat streaming, progress)
//! - `GET|PUT /api/v1/store/{name}`: per-user settings, with server-managed models
//! - `POST /api/v1/upload?dir=…&name=…`: raw file body into a workspace folder
//! - `GET /api/v1/file?path=…`: file bytes from a workspace (images, PDFs)
//! - `POST /api/v1/llm/chat/completions`, `POST /api/v1/llm/embeddings`: proxy
//!   to the server's models, so API keys never reach the browser
//! - `POST /api/v1/admin/users`, `POST /api/v1/admin/workspaces`: org admins
//! - anything else: the web app's files (SPA fallback to `index.html`)

pub(crate) mod admin;
pub(crate) mod agent_api;
pub(crate) mod auth;
pub(crate) mod bridge;
pub(crate) mod collab;
#[rustfmt::skip]
pub(crate) mod bridge_generated;
pub(crate) mod events;
pub(crate) mod fetch_proxy;
pub(crate) mod connector_runner;
mod http;
pub(crate) mod connectors;
pub(crate) mod data_intel;
pub(crate) mod data_keys;
pub(crate) mod neo4j;
pub(crate) mod openapi;
pub(crate) mod mineru;
pub(crate) mod secrets;
pub(crate) mod jobs;
mod mcp;
pub(crate) mod rate_limit;
pub(crate) mod storage;
pub(crate) mod webhooks;
pub(crate) mod activity;
mod oauth;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tiny_http::{Header, Method, Response, StatusCode};

use crate::agent::provider::LlmConfig;
use crate::agent::tools::WebSearchConfig;
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::tenancy::{self, Identity};

const MAX_JSON_BODY: usize = 50 * 1024 * 1024;
const MAX_UPLOAD: usize = 500 * 1024 * 1024;
const EVENT_WAIT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Default)]
pub struct ServerConfig {
    pub bind: String,
    pub data_dir: PathBuf,
    pub web_dir: PathBuf,
    pub database_url: String,
    pub public_url: Option<String>,
    pub secure_cookies: bool,
    pub llm: Option<LlmConfig>,
    pub vision: Option<LlmConfig>,
    pub embedding: Option<SearchEmbeddingConfig>,
    pub web_search: Option<WebSearchConfig>,
    pub reranker: Option<crate::commands::rerank::RerankerConfig>,
    pub knowledge_graph: bool,
    pub figures: bool,
    pub admin_email: Option<String>,
    pub admin_password: Option<String>,
    pub org_name: String,
    /// Requests handled at once (`LLM_WIKI_WORKERS`, default 32, the database
    /// pool size). Waiting for
    /// events and idle connections do not count.
    pub workers: usize,
    /// Shared secret for ingest workers (`LLM_WIKI_WORKER_TOKEN`); worker
    /// routes are off without it.
    pub worker_token: Option<String>,
    /// URL the worker uses to reach this server (model proxy base for it).
    pub internal_url: Option<String>,
    /// Durable file store: `gs://bucket/prefix`, `s3://bucket/prefix` (S3,
    /// R2 and other S3-compatible stores) or `local:/path`. Unset keeps
    /// files only on this instance's disk (single server).
    pub storage: Option<String>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// JSON from an environment variable, or from the file it names (`@/path`).
fn env_json<T: DeserializeOwned>(name: &str) -> Result<Option<T>, String> {
    let Some(raw) = env(name) else { return Ok(None) };
    let text = match raw.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("{name}: cannot read {path}: {e}"))?,
        None => raw,
    };
    serde_json::from_str(&text).map(Some).map_err(|e| format!("{name} is not valid JSON for this setting: {e}"))
}

fn env_flag(name: &str, default: bool) -> bool {
    env(name).map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on")).unwrap_or(default)
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, String> {
        // Render sets RENDER_EXTERNAL_URL (https://<service>.onrender.com).
        let public_url = env("LLM_WIKI_PUBLIC_URL").or_else(|| env("RENDER_EXTERNAL_URL")).map(|u| u.trim_end_matches('/').to_string());
        let secure_default = public_url.as_deref().is_some_and(|u| u.starts_with("https://"));
        Ok(Self {
            bind: env("LLM_WIKI_BIND").unwrap_or_else(|| "0.0.0.0:8080".into()),
            data_dir: PathBuf::from(env("LLM_WIKI_DATA_DIR").unwrap_or_else(|| "./data".into())),
            web_dir: PathBuf::from(env("LLM_WIKI_WEB_DIR").unwrap_or_else(|| "./dist-web".into())),
            database_url: env("LLM_WIKI_DATABASE_URL").ok_or("LLM_WIKI_DATABASE_URL is required (Postgres with pgvector)")?,
            secure_cookies: env_flag("LLM_WIKI_SECURE_COOKIES", secure_default),
            public_url,
            llm: env_json("LLM_WIKI_LLM")?,
            vision: env_json("LLM_WIKI_VISION")?,
            embedding: env_json("LLM_WIKI_EMBEDDING")?,
            web_search: env_json("LLM_WIKI_WEB_SEARCH")?,
            reranker: env_json("LLM_WIKI_RERANKER")?,
            knowledge_graph: env_flag("LLM_WIKI_KNOWLEDGE_GRAPH", true),
            figures: env_flag("LLM_WIKI_FIGURES", false),
            admin_email: env("LLM_WIKI_ADMIN_EMAIL"),
            admin_password: env("LLM_WIKI_ADMIN_PASSWORD"),
            org_name: env("LLM_WIKI_ORG_NAME").unwrap_or_else(|| "My organization".into()),
            workers: env("LLM_WIKI_WORKERS").and_then(|v| v.parse().ok()).unwrap_or(32),
            worker_token: env("LLM_WIKI_WORKER_TOKEN").filter(|t| t.len() >= 24),
            // A bare "host:port" (as Render's fromService gives) is an HTTP address.
            internal_url: env("LLM_WIKI_INTERNAL_URL")
                .map(|u| if u.contains("://") { u } else { format!("http://{u}") })
                .map(|u| u.trim_end_matches('/').to_string()),
            storage: env("LLM_WIKI_STORAGE"),
        })
    }
}

// ── Shared state ────────────────────────────────────────────────────────

pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime"))
}

pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    runtime().block_on(future)
}

static STORAGE: OnceLock<Option<storage::Storage>> = OnceLock::new();

/// The durable store, when `LLM_WIKI_STORAGE` is set.
pub(crate) fn durable() -> Option<&'static storage::Storage> {
    STORAGE.get().and_then(|s| s.as_ref())
}

fn open_storage(config: &ServerConfig) -> Result<Option<storage::Storage>, String> {
    let Some(spec) = config.storage.as_deref() else { return Ok(None) };
    let store: Box<dyn storage::ObjectStore> = if let Some(rest) = spec.strip_prefix("gs://") {
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        if bucket.is_empty() {
            return Err("LLM_WIKI_STORAGE=gs:// needs a bucket name".into());
        }
        Box::new(storage::GcsStore::new(bucket, prefix))
    } else if let Some(rest) = spec.strip_prefix("s3://") {
        // AWS S3, Cloudflare R2, Backblaze B2, MinIO… (see storage::S3Store).
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        Box::new(storage::S3Store::from_env(bucket, prefix)?)
    } else if let Some(dir) = spec.strip_prefix("local:") {
        Box::new(storage::LocalStore { root: PathBuf::from(dir) })
    } else {
        return Err(format!("LLM_WIKI_STORAGE must be gs://bucket[/prefix], s3://bucket[/prefix] or local:/path, got {spec}"));
    };
    let data_dir = config.data_dir.canonicalize().unwrap_or_else(|_| config.data_dir.clone());
    Ok(Some(storage::Storage::new(store, data_dir)))
}

/// Make this instance's copy of a project current (adopting it into the
/// store the first time). Storage problems are logged, never fatal.
pub(crate) fn before_project(root: &Path, user: &str) {
    let Some(st) = durable() else { return };
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if let Err(e) = block_on(st.adopt(&root, user)) {
        eprintln!("[storage] adopt {} failed: {e}", root.display());
    }
    if let Err(e) = block_on(st.pull(&root)) {
        eprintln!("[storage] pull {} failed: {e}", root.display());
    }
}

/// Upload whatever changed in a project after a write. Rescans the project
/// (cheap: unchanged files are recognised by size and time), so a failed
/// upload is retried by the next write.
pub(crate) fn after_write(root: &Path, user: &str) {
    let Some(st) = durable() else { return };
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    match block_on(st.sync_up(&root, &[root.clone()], user)) {
        Ok(n) if n > 0 => eprintln!("[storage] {} file(s) saved from {}", n, root.display()),
        Ok(_) => {}
        Err(e) => eprintln!("[storage] saving {} failed (will retry on the next change): {e}", root.display()),
    }
}

pub(crate) struct Agents {
    pub sessions: crate::agent::session::AgentSessionStore,
    pub cancels: crate::agent::cancel::AgentCancellationRegistry,
}

pub(crate) fn agents() -> &'static Agents {
    static AGENTS: OnceLock<Agents> = OnceLock::new();
    AGENTS.get_or_init(|| Agents { sessions: Default::default(), cancels: Default::default() })
}

// ── Entry point ─────────────────────────────────────────────────────────

pub fn run() -> Result<(), String> {
    let config = Arc::new(ServerConfig::from_env()?);
    std::fs::create_dir_all(&config.data_dir).map_err(|e| format!("data folder {}: {e}", config.data_dir.display()))?;
    let opened = open_storage(&config)?;
    if let Some(st) = &opened {
        eprintln!("[server] durable files in {}", st.store.describe());
    }
    let shared = opened.is_some();
    let _ = STORAGE.set(opened);
    // Several instances share files through the store; their live events
    // travel through Postgres too.
    if shared {
        events::start_bus(&config.database_url);
        eprintln!("[server] multi-instance events on (Postgres LISTEN/NOTIFY)");
    }
    // Size the connection pools to this instance's share of Postgres.
    match block_on(crate::commands::source_index::fit_pools_to_database(&config.database_url)) {
        Ok(note) => eprintln!("[db] {note}"),
        Err(err) => eprintln!("[db] could not read Postgres connection limits ({err}); using the configured pool sizes"),
    }
    crate::commands::source_index::set_active_config(Some(crate::commands::source_index::SourceIndexConfig {
        enabled: true,
        postgres_url: config.database_url.clone(),
        knowledge_graph: config.knowledge_graph,
        images: config.figures,
        reranker: config.reranker.clone(),
    }));
    if let (Some(email), Some(password)) = (&config.admin_email, &config.admin_password) {
        let workspaces = config.data_dir.join("workspaces");
        if block_on(auth::bootstrap(email, password, &config.org_name, &workspaces))? {
            eprintln!("[server] initialized admin sign-in for {email}");
        }
    }
    if config.llm.is_none() {
        eprintln!("[server] warning: LLM_WIKI_LLM is not set; chat and wiki building will not work");
    }
    if config.embedding.is_none() {
        eprintln!("[server] warning: LLM_WIKI_EMBEDDING is not set; search falls back to keywords");
    }
    secrets::init(&config.data_dir);
    connector_runner::start(&config);
    neo4j::start(&config);
    mineru::start(&config);
    webhooks::start();
    start_memory_consolidation(&config);
    block_on(http::serve(config))
}

/// Memory consolidation between conversations (commands/memory_consolidate.rs):
/// every `LLM_WIKI_MEMORY_CONSOLIDATE_MINUTES` (default 60, 0 = off), each
/// project whose memories changed since its last run.
fn start_memory_consolidation(config: &std::sync::Arc<ServerConfig>) {
    use crate::commands::memory_consolidate::{consolidate, due_projects, interval_minutes, ConsolidateOptions};
    let minutes = interval_minutes();
    if minutes == 0 {
        eprintln!("[memory] consolidation off (LLM_WIKI_MEMORY_CONSOLIDATE_MINUTES=0)");
        return;
    }
    let config = config.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(minutes * 60));
        let due = match block_on(due_projects(50)) {
            Ok(due) => due,
            Err(err) => {
                eprintln!("[memory] consolidation skipped: {err}");
                continue;
            }
        };
        for key in due {
            match block_on(consolidate(&key, config.llm.as_ref(), config.embedding.as_ref(), &ConsolidateOptions::default())) {
                Ok(report) if report.linked + report.merged + report.profiles_rebuilt + report.share_proposals > 0 || !report.errors.is_empty() => {
                    eprintln!("[memory] consolidated {key}: {}", serde_json::to_string(&report).unwrap_or_default())
                }
                Ok(_) => {}
                Err(err) => eprintln!("[memory] consolidation of {key} failed: {err}"),
            }
        }
    });
}

// ── Request handling ────────────────────────────────────────────────────

struct Ctx<'a> {
    method: Method,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    config: &'a ServerConfig,
}

impl Ctx<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
    fn param(&self, name: &str) -> Option<String> {
        self.query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == name).then(|| percent_decode(v))
        })
    }
    fn cookie(&self, name: &str) -> Option<String> {
        self.header("cookie")?.split(';').find_map(|part| {
            let (k, v) = part.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    }
    /// The browser origin for URLs handed to the web app.
    fn origin(&self) -> String {
        if let Some(url) = &self.config.public_url {
            return url.clone();
        }
        let proto = self.header("x-forwarded-proto").unwrap_or("http");
        let host = self.header("x-forwarded-host").or(self.header("host")).unwrap_or("localhost");
        format!("{proto}://{host}")
    }
    /// State-changing requests from another site are refused (cookies are
    /// SameSite=Lax too).
    fn same_origin(&self) -> bool {
        match self.header("origin") {
            None => true,
            Some(origin) => {
                let host = self.header("x-forwarded-host").or(self.header("host")).unwrap_or("");
                origin.split("://").nth(1).is_some_and(|o| o == host)
                    || self.config.public_url.as_deref() == Some(origin.trim_end_matches('/'))
            }
        }
    }
}

pub(crate) fn percent_decode(value: &str) -> String {
    let bytes = value.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

type Reply = Response<Box<dyn Read + Send>>;

fn reply(status: u16, body: Vec<u8>, content_type: &str, extra: Vec<Header>) -> Reply {
    let mut headers = vec![
        Header::from_bytes("Content-Type", content_type).unwrap(),
        Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap(),
        Header::from_bytes("Referrer-Policy", "same-origin").unwrap(),
    ];
    headers.extend(extra);
    let len = body.len();
    Response::new(StatusCode(status), headers, Box::new(std::io::Cursor::new(body)) as Box<dyn Read + Send>, Some(len), None)
}

fn json_reply(status: u16, value: Value) -> Reply {
    reply(status, value.to_string().into_bytes(), "application/json", vec![Header::from_bytes("Cache-Control", "no-store").unwrap()])
}

fn error(status: u16, message: impl Into<String>) -> Reply {
    json_reply(status, json!({ "ok": false, "error": message.into() }))
}

/// The signed-in user for the event endpoints (long-poll and stream), which
/// the async layer serves itself so a waiting tab holds no thread.
fn event_user(ctx: &Ctx) -> Result<String, Reply> {
    match identity(ctx) {
        Ok(Some(identity)) => {
            block_on(admin::touch(&identity.user.id));
            Ok(identity.user.id)
        }
        Ok(None) => Err(error(401, "Sign in required")),
        Err(e) => Err(error(503, format!("Accounts are unavailable: {e}"))),
    }
}

/// A request carrying a personal `lwk_` API key (agents, the MCP server).
/// Browsers never send one on their own, so it needs no origin check.
fn has_api_key(ctx: &Ctx) -> bool {
    ctx.header("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|key| key.trim().starts_with(tenancy::KEY_PREFIX))
}

/// A request from an ingest worker (constant-time token check).
fn is_worker(ctx: &Ctx) -> bool {
    let Some(expected) = ctx.config.worker_token.as_deref() else { return false };
    let given = ctx
        .header("x-llm-wiki-worker")
        .or_else(|| ctx.header("authorization").and_then(|v| v.strip_prefix("Bearer ")))
        .unwrap_or("");
    given.len() == expected.len() && given.bytes().zip(expected.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

fn identity(ctx: &Ctx) -> Result<Option<Identity>, String> {
    // Workers act as the user who queued the job; the path guard then
    // applies that user's access exactly as for the user.
    if is_worker(ctx) {
        if let Some(user) = ctx.header("x-llm-wiki-act-as").filter(|u| !u.is_empty()) {
            return match block_on(tenancy::identity_for_user(user))? {
                Some(mut identity) => {
                    identity.workspaces.extend(block_on(crate::commands::projects::access_entries(&identity))?);
                    Ok(Some(identity))
                }
                None => Ok(None),
            };
        }
    }
    let found = 'found: {
        if let Some(key) = ctx.header("authorization").and_then(|v| v.strip_prefix("Bearer ")).map(str::trim) {
            if key.starts_with(tenancy::KEY_PREFIX) {
                break 'found block_on(tenancy::authenticate(key))?;
            }
        }
        match ctx.cookie(auth::SESSION_COOKIE) {
            Some(token) => block_on(auth::session_identity(&token))?,
            None => None,
        }
    };
    // Projects the user can open join the path guard's list; a key limited
    // to some projects then drops the rest.
    match found {
        Some(mut identity) => {
            identity.workspaces.extend(block_on(crate::commands::projects::access_entries(&identity))?);
            identity.apply_key_limits();
            Ok(Some(identity))
        }
        None => Ok(None),
    }
}

fn body_json<T: DeserializeOwned>(body: &[u8]) -> Result<T, Reply> {
    serde_json::from_slice(body).map_err(|e| error(400, format!("Invalid JSON: {e}")))
}

fn route(ctx: &Ctx, body: Vec<u8>) -> Reply {
    let path = ctx.path.as_str();
    if path == "/health" || path == "/api/v1/health" {
        // Database pool use, so load balancers and dashboards can see pressure.
        let db = crate::commands::source_index::pool_status()
            .map(|(size, available, waiting)| json!({ "connections": size, "idle": available, "waiting": waiting }));
        return json_reply(200, json!({ "ok": true, "server": "llm-wiki-server", "version": env!("CARGO_PKG_VERSION"), "db": db }));
    }
    if oauth::handles(path) {
        return oauth::route(ctx, &body);
    }
    if !path.starts_with("/api/") {
        return static_file(ctx);
    }
    // Workers and agents authenticate with a secret token or API key; the
    // origin check is for browsers (cookies).
    if ctx.method != Method::Get && !ctx.same_origin() && !is_worker(ctx) && !has_api_key(ctx) {
        return error(403, "Cross-site request refused");
    }
    if path == "/api/v1/auth/login" && ctx.method == Method::Post {
        return login(ctx, &body);
    }
    // The agent API's description is public, so client generators can fetch it.
    if ctx.method == Method::Get && (path == "/api/v1/agent/openapi.json" || path == "/api/v1/openapi.json") {
        return json_reply(200, openapi::spec());
    }
    if let Some(rest) = path.strip_prefix("/api/v1/invites/") {
        return invite_route(ctx, rest, &body);
    }
    if is_worker(ctx) {
        if let Some(reply) = worker_route(ctx, &body) {
            return reply;
        }
    }
    let identity = match identity(ctx) {
        Ok(Some(identity)) => {
            block_on(admin::touch(&identity.user.id));
            identity
        }
        Ok(None) => return error(401, "Sign in required"),
        Err(e) => return error(503, format!("Accounts are unavailable: {e}")),
    };
    // Keys with chosen scopes and service keys are for agents: the agent API
    // (where each route's scope is checked) and who-am-I, nothing else.
    if (identity.is_scoped_key() || identity.is_service_key()) && !path.starts_with("/api/v1/agent/") && path != "/api/v1/auth/me" {
        return error(403, "This API key can only use the agent API (/api/v1/agent/…) and /mcp");
    }
    match (&ctx.method, path) {
        (Method::Post, "/api/v1/auth/logout") => logout(ctx),
        (Method::Get, "/api/v1/auth/me") => json_reply(200, me(&identity)),
        (Method::Post, "/api/v1/auth/password") => change_password(&identity, &body),
        (_, p) if p == "/api/v1/auth/keys" || p.starts_with("/api/v1/auth/keys/") => api_keys(ctx, &identity, &p["/api/v1/auth/keys".len()..], &body),
        (Method::Post, "/api/v1/bridge") => {
            #[derive(Deserialize)]
            struct Call {
                command: String,
                #[serde(default)]
                args: Value,
            }
            let mut call: Call = match body_json(&body) {
                Ok(call) => call,
                Err(reply) => return reply,
            };
            let bctx = bridge::Ctx { identity: &identity, config: ctx.config };
            if let Err(e) = bctx.personalise_args(&mut call.args) {
                return json_reply(200, json!({ "ok": false, "error": e }));
            }
            let roots = bctx.project_roots_in(&call.args);
            for root in &roots {
                before_project(root, &identity.user.id);
            }
            let result = bridge::dispatch(&bctx, &call.command, &call.args);
            if result.is_ok() && bridge::changes_files(&call.command) {
                for root in &roots {
                    after_write(root, &identity.user.id);
                }
                // A person editing a wiki page (imports are logged by their result).
                if !is_worker(ctx) && matches!(call.command.as_str(), "write_file" | "write_file_atomic" | "apply_text_selection_edit") {
                    if let Some(page) = call.args.get("path").or_else(|| call.args.get("filePath")).and_then(Value::as_str) {
                        if page.contains("/wiki/") && page.ends_with(".md") {
                            let target = page.rsplit("/wiki/").next().unwrap_or(page);
                            let project = project_of(&identity, ctx.config, Path::new(page))
                                .or_else(|| call.args.get("projectPath").and_then(Value::as_str).and_then(|p| project_of(&identity, ctx.config, Path::new(p))));
                            activity(&identity, project.as_deref(), "page.edited", target, json!({}));
                        }
                    }
                }
            }
            match result {
                Ok(result) => json_reply(200, json!({ "ok": true, "result": result })),
                Err(e) => json_reply(200, json!({ "ok": false, "error": e })),
            }
        }
        (Method::Get, "/api/v1/events") => {
            let after = ctx.param("after").and_then(|v| v.parse().ok());
            match after {
                None => json_reply(200, json!({ "ok": true, "events": [], "cursor": events::cursor(&identity.user.id) })),
                // Normally answered by the async layer (http.rs); kept for completeness.
                Some(after) => {
                    let (list, cursor) = events::poll(&identity.user.id, after, EVENT_WAIT);
                    json_reply(200, json!({ "ok": true, "events": list, "cursor": cursor }))
                }
            }
        }
        (Method::Post, "/api/v1/upload") => upload(ctx, &identity, &body),
        (Method::Get, "/api/v1/fetch") => fetch_url(ctx),
        (Method::Get, "/api/v1/file") => file(ctx, &identity),
        (Method::Post, "/api/v1/llm/chat/completions") => proxy_llm(ctx, &body, false),
        (Method::Post, "/api/v1/llm/embeddings") => proxy_llm(ctx, &body, true),
        (Method::Post, "/api/v1/admin/users") => admin_create_user(ctx, &identity, &body),
        (_, p) if p.starts_with("/api/v1/admin/") && p != "/api/v1/admin/workspaces" => admin_route(ctx, &identity, &p["/api/v1/admin/".len()..], &body),
        (Method::Post, "/api/v1/admin/workspaces") => admin_create_workspace(ctx, &identity, &body),
        (Method::Get, "/api/v1/ingest") | (Method::Post, "/api/v1/ingest") => ingest_route(ctx, &identity, &body),
        (Method::Get, "/api/v1/file/versions") => file_versions(ctx, &identity),
        (Method::Get, "/api/v1/notifications") => match block_on(collab::list_notifications(&identity.user.id, 50)) {
            Ok((list, unread)) => json_reply(200, json!({ "ok": true, "notifications": list, "unread": unread })),
            Err(e) => error(500, e),
        },
        (Method::Post, "/api/v1/notifications/read") => {
            #[derive(Deserialize, Default)]
            struct Read {
                #[serde(default)]
                ids: Vec<i64>,
            }
            let req: Read = serde_json::from_slice(&body).unwrap_or_default();
            match block_on(collab::mark_read(&identity.user.id, &req.ids)) {
                Ok(n) => json_reply(200, json!({ "ok": true, "marked": n })),
                Err(e) => error(500, e),
            }
        }
        (_, p) if p == "/api/v1/comments" || p.starts_with("/api/v1/comments/") => comments_route(ctx, &identity, &p["/api/v1/comments".len()..], &body),
        (Method::Get, "/api/v1/org/people") => match block_on(crate::commands::projects::org_people(&identity)) {
            Ok(people) => json_reply(200, json!({ "ok": true, "people": people })),
            Err(e) => error(500, e),
        },
        _ => {
            if let Some(name) = path.strip_prefix("/api/v1/store/") {
                return store(ctx, &identity, name, &body);
            }
            if let Some(rest) = path.strip_prefix("/api/v1/agent/") {
                let host = agent_api::ServerHost { identity: &identity, config: ctx.config };
                return match agent_api::route(&host, &ctx.method, rest, &ctx.query, &body) {
                    Some(response) => json_reply(response.status, response.body),
                    None => error(404, "Not found"),
                };
            }
            if let Some(rest) = path.strip_prefix("/api/v1/projects") {
                return projects_route(ctx, &identity, rest, &body);
            }
            error(404, "Not found")
        }
    }
}

// ── API keys ────────────────────────────────────────────────────────────

/// A person's own API keys, for agents such as the llm-wiki MCP server:
/// `GET /api/v1/auth/keys`, `POST /api/v1/auth/keys` {label, kind, scopes,
/// projectIds, expiresInDays, ratePerSecond, rateBurst, dailyQuota} (see
/// `tenancy::KeyOptions`; the key is shown once), `GET …/keys/{id}/usage?days=30`,
/// `POST /api/v1/auth/keys/{id}/revoke`. Managed only from a
/// signed-in browser, so a leaked key cannot mint more.
fn api_keys(ctx: &Ctx, identity: &Identity, rest: &str, body: &[u8]) -> Reply {
    if has_api_key(ctx) || is_worker(ctx) {
        return error(403, "API keys are managed from the web app");
    }
    let user = &identity.user.id;
    match (&ctx.method, rest) {
        (Method::Get, "") => match block_on(tenancy::list_api_keys(user)) {
            Ok(keys) => json_reply(200, json!({ "ok": true, "keys": keys })),
            Err(e) => error(500, e),
        },
        (Method::Post, "") => {
            let options: tenancy::KeyOptions = if body.is_empty() { Default::default() } else {
                match body_json(body) {
                    Ok(options) => options,
                    Err(reply) => return reply,
                }
            };
            let mut options = match options.validated() {
                Ok(options) => options,
                Err(e) => return error(400, e),
            };
            if options.label.is_empty() {
                options.label = if options.kind == "service" { "Service key".into() } else { "Agent key".into() };
            }
            // A key can be limited only to projects its owner can open.
            if let Some(unknown) = options.project_ids.iter().find(|p| identity.workspace(p).is_none()) {
                return error(400, format!("Unknown project: {unknown}"));
            }
            let label = options.label.clone();
            match block_on(tenancy::issue_api_key_with(user, &options)) {
                Ok(key) => {
                    activity(identity, None, "apikey.created", &label, json!({ "prefix": key.prefix, "kind": options.kind, "scopes": options.scopes }));
                    json_reply(200, json!({ "ok": true, "key": key, "label": label }))
                }
                Err(e) => error(500, e),
            }
        }
        (Method::Get, r) if r.ends_with("/usage") => {
            let id = r.trim_start_matches('/').trim_end_matches("/usage");
            let days = ctx.param("days").and_then(|d| d.parse().ok()).unwrap_or(30);
            match block_on(tenancy::key_usage(user, id, days)) {
                Ok(Some(usage)) => json_reply(200, json!({ "ok": true, "usage": usage })),
                Ok(None) => error(404, "Unknown key"),
                Err(e) => error(500, e),
            }
        }
        (Method::Post, r) if r.ends_with("/revoke") => {
            let id = r.trim_start_matches('/').trim_end_matches("/revoke");
            match block_on(tenancy::revoke_own_api_key(user, id)) {
                Ok(true) => json_reply(200, json!({ "ok": true })),
                Ok(false) => error(404, "Unknown key"),
                Err(e) => error(500, e),
            }
        }
        _ => error(404, "Not found"),
    }
}

// ── Comments ────────────────────────────────────────────────────────────

/// `GET /api/v1/comments?projectPath=…&page=wiki/x.md`, `POST /api/v1/comments`
/// {projectPath, page, body}, `POST /api/v1/comments/{id}` {projectPath,
/// action: resolve | reopen | delete}. Anyone who can read the project may
/// comment; editors and owners moderate.
fn comments_route(ctx: &Ctx, identity: &Identity, rest: &str, body: &[u8]) -> Reply {
    let bctx = bridge::Ctx { identity, config: ctx.config };
    let access_for = |project_path: &str| -> Result<&tenancy::WorkspaceAccess, Reply> {
        bctx.check_path(project_path, false).map_err(|e| error(403, e))?;
        bctx.workspace_for(Path::new(project_path)).ok_or_else(|| error(403, "No access"))
    };
    if ctx.method == Method::Get {
        let (Some(project_path), Some(page)) = (ctx.param("projectPath"), ctx.param("page")) else {
            return error(400, "projectPath and page are required");
        };
        let access = match access_for(&project_path) {
            Ok(a) => a,
            Err(r) => return r,
        };
        return match block_on(collab::list_comments(&access.workspace.id, &page)) {
            Ok(list) => json_reply(200, json!({ "ok": true, "comments": list })),
            Err(e) => error(500, e),
        };
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Post {
        project_path: String,
        #[serde(default)]
        page: String,
        #[serde(default)]
        body: String,
        #[serde(default)]
        action: String,
    }
    let req: Post = match body_json(body) {
        Ok(req) => req,
        Err(reply) => return reply,
    };
    let access = match access_for(&req.project_path) {
        Ok(a) => a,
        Err(r) => return r,
    };
    let project_id = access.workspace.id.clone();
    let project_name = access.workspace.name.clone();
    let id = rest.trim_matches('/');
    if id.is_empty() {
        let owner = access.workspace.owner_user_id.clone();
        match block_on(collab::add_comment(&project_id, &req.page, &identity.user.id, &req.body, owner.as_deref())) {
            Ok((comment, audience)) => {
                let who = if identity.user.name.is_empty() { identity.user.email.clone() } else { identity.user.name.clone() };
                let page_name = req.page.rsplit('/').next().unwrap_or(&req.page).trim_end_matches(".md").to_string();
                let preview: String = req.body.chars().take(140).collect();
                for user in audience {
                    block_on(collab::notify(
                        &user,
                        "comment",
                        &format!("{who} commented on {page_name} in {project_name}"),
                        &preview,
                        Some(&project_id),
                        Some(&req.page),
                        Some(&identity.user.id),
                    ));
                }
                activity(identity, Some(&project_id), "comment.added", &req.page, json!({}));
                json_reply(200, json!({ "ok": true, "comment": comment }))
            }
            Err(e) => error(400, e),
        }
    } else {
        let Ok(comment_id) = id.parse::<i64>() else { return error(400, "Invalid comment id") };
        let moderate = access.role == "owner" || access.role == "editor";
        match block_on(collab::change_comment(comment_id, &project_id, &identity.user.id, moderate, &req.action)) {
            Ok(page) => {
                activity(identity, Some(&project_id), &format!("comment.{}", req.action), &page, json!({}));
                json_reply(200, json!({ "ok": true }))
            }
            Err(e) => error(403, e),
        }
    }
}

// ── Activity ────────────────────────────────────────────────────────────

/// Record an action by the signed-in user (project may be None for
/// organization-level actions).
pub(crate) fn activity(identity: &Identity, project_id: Option<&str>, action: &str, target: &str, detail: Value) {
    block_on(admin::log(&identity.org.id, project_id, Some(&identity.user.id), action, target, detail));
}

/// Project id (projects or older workspaces) for a path the user can reach.
fn project_of(identity: &Identity, config: &ServerConfig, path: &Path) -> Option<String> {
    bridge::Ctx { identity, config }.workspace_for(path).map(|w| w.workspace.id.clone())
}

// ── Auth routes ─────────────────────────────────────────────────────────

fn session_cookie(ctx: &Ctx, token: &str, max_age: i64) -> Header {
    let secure = if ctx.config.secure_cookies { "; Secure" } else { "" };
    Header::from_bytes(
        "Set-Cookie",
        format!("{}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}", auth::SESSION_COOKIE),
    )
    .unwrap()
}

fn me(identity: &Identity) -> Value {
    json!({
        "ok": true,
        "user": { "id": identity.user.id, "email": identity.user.email, "name": identity.user.name, "role": identity.user.role },
        "org": identity.org,
        "key": identity.key,
        "workspaces": identity.workspaces.iter().map(|w| json!({
            "id": w.workspace.id,
            "name": w.workspace.name,
            "kind": w.workspace.kind,
            "role": w.role,
            "path": w.workspace.project_path,
        })).collect::<Vec<_>>(),
    })
}

fn login(ctx: &Ctx, body: &[u8]) -> Reply {
    #[derive(Deserialize)]
    struct Login {
        email: String,
        password: String,
    }
    let req: Login = match body_json(body) {
        Ok(req) => req,
        Err(reply) => return reply,
    };
    match block_on(auth::login(&req.email, &req.password)) {
        Ok(Some(token)) => {
            let identity = block_on(auth::session_identity(&token)).ok().flatten();
            if let Some(identity) = &identity {
                activity(identity, None, "signed_in", &identity.user.email, json!({}));
            }
            let mut response = json_reply(200, identity.as_ref().map(me).unwrap_or_else(|| json!({ "ok": true })));
            response.add_header(session_cookie(ctx, &token, 14 * 24 * 3600));
            response
        }
        Ok(None) => error(401, "Wrong email or password"),
        Err(e) => error(503, e),
    }
}

fn logout(ctx: &Ctx) -> Reply {
    if let Some(token) = ctx.cookie(auth::SESSION_COOKIE) {
        let _ = block_on(auth::logout(&token));
    }
    let mut response = json_reply(200, json!({ "ok": true }));
    response.add_header(session_cookie(ctx, "", 0));
    response
}

fn change_password(identity: &Identity, body: &[u8]) -> Reply {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Change {
        current_password: String,
        new_password: String,
    }
    let req: Change = match body_json(body) {
        Ok(req) => req,
        Err(reply) => return reply,
    };
    match block_on(auth::login(&identity.user.email, &req.current_password)) {
        Ok(Some(token)) => {
            let _ = block_on(auth::logout(&token));
        }
        Ok(None) => return error(403, "Current password is wrong"),
        Err(e) => return error(503, e),
    }
    match block_on(auth::set_password(&identity.user.id, &req.new_password)) {
        Ok(()) => json_reply(200, json!({ "ok": true, "signedOut": true })),
        Err(e) => error(400, e),
    }
}

/// `/api/v1/invites/{token}` (GET: what it is for) and
/// `/api/v1/invites/{token}/accept` (POST {name, password}: create the
/// account and sign in). No session needed.
fn invite_route(ctx: &Ctx, rest: &str, body: &[u8]) -> Reply {
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    match (&ctx.method, parts.as_slice()) {
        (Method::Get, [token]) => match block_on(admin::invite_info(token)) {
            Ok(Some(info)) => json_reply(200, json!({ "ok": true, "invite": info })),
            Ok(None) => error(404, "This invitation is no longer valid. Ask your admin for a new link."),
            Err(e) => error(503, e),
        },
        (Method::Post, [token, "accept"]) => {
            #[derive(Deserialize)]
            struct Accept {
                #[serde(default)]
                name: String,
                password: String,
            }
            let req: Accept = match body_json(body) {
                Ok(req) => req,
                Err(reply) => return reply,
            };
            let email = match block_on(admin::invite_info(token)) {
                Ok(Some(info)) => info["email"].as_str().unwrap_or_default().to_string(),
                Ok(None) => return error(404, "This invitation is no longer valid. Ask your admin for a new link."),
                Err(e) => return error(503, e),
            };
            let root = ctx.config.data_dir.join("workspaces").join("users");
            match block_on(admin::accept_invite(token, &req.name, &req.password, &root)) {
                Ok(_) => match block_on(auth::login(&email, &req.password)) {
                    Ok(Some(session)) => {
                        let identity = block_on(auth::session_identity(&session)).ok().flatten();
                        let mut response = json_reply(200, identity.as_ref().map(me).unwrap_or_else(|| json!({ "ok": true })));
                        response.add_header(session_cookie(ctx, &session, 14 * 24 * 3600));
                        response
                    }
                    _ => json_reply(200, json!({ "ok": true })),
                },
                Err(e) => error(400, e),
            }
        }
        _ => error(404, "Not found"),
    }
}

/// Organization administration (admins only; checked in `admin.rs`).
fn admin_route(ctx: &Ctx, identity: &Identity, rest: &str, body: &[u8]) -> Reply {
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    if identity.user.role != "admin" {
        return error(403, "Only admins can do this");
    }
    let before = ctx.param("before").and_then(|v| v.parse::<i64>().ok());
    let result: Result<Value, String> = match (&ctx.method, parts.as_slice()) {
        (Method::Get, ["people"]) => block_on(admin::people(identity)).map(|p| json!({ "people": p })),
        (Method::Patch, ["people", user_id]) => {
            #[derive(Deserialize)]
            struct Change {
                #[serde(default)]
                role: Option<String>,
                #[serde(default)]
                disabled: Option<bool>,
            }
            match body_json::<Change>(body) {
                Ok(change) => block_on(async {
                    if let Some(role) = change.role {
                        admin::set_role(identity, user_id, &role).await?;
                    }
                    if let Some(disabled) = change.disabled {
                        admin::set_disabled(identity, user_id, disabled).await?;
                    }
                    Ok::<_, String>(json!({}))
                }),
                Err(reply) => return reply,
            }
        }
        (Method::Post, ["people", user_id, "password"]) => {
            #[derive(Deserialize)]
            struct Reset {
                password: String,
            }
            match body_json::<Reset>(body) {
                Ok(req) => block_on(admin::reset_password(identity, user_id, &req.password)).map(|_| json!({})),
                Err(reply) => return reply,
            }
        }
        (Method::Get, ["invites"]) => block_on(admin::pending_invites(identity)).map(|i| json!({ "invites": i })),
        (Method::Post, ["invites"]) => {
            #[derive(Deserialize)]
            struct New {
                email: String,
                #[serde(default)]
                role: String,
            }
            match body_json::<New>(body) {
                Ok(req) => block_on(admin::create_invite(identity, &req.email, &req.role)).map(|invite| {
                    let link = format!("{}/invite/{}", ctx.origin(), invite.token.clone().unwrap_or_default());
                    json!({ "invite": invite, "link": link })
                }),
                Err(reply) => return reply,
            }
        }
        (Method::Delete, ["invites", id]) => block_on(admin::revoke_invite(identity, id)).map(|_| json!({})),
        (Method::Get, ["audit"]) => block_on(admin::org_audit(&identity.org.id, 100, before)).map(|mut list| {
            // Private projects stay private from admins: the action is shown,
            // names and files inside projects they cannot open are not.
            for item in list.iter_mut() {
                let hidden = item.project_id.as_deref().is_some_and(|id| !identity.workspaces.iter().any(|w| w.workspace.id == id));
                if hidden {
                    item.project_name = Some("a private project".to_string());
                    item.target = String::new();
                    item.detail = Value::Null;
                }
            }
            json!({ "activity": list })
        }),
        (Method::Get, ["usage"]) => block_on(admin::usage(identity)).map(|u| json!({ "usage": u })),
        _ => return error(404, "Not found"),
    };
    match result {
        Ok(mut value) => {
            value["ok"] = json!(true);
            json_reply(200, value)
        }
        Err(e) if e.starts_with("Only admins") => error(403, e),
        Err(e) => error(400, e),
    }
}

fn admin_create_user(ctx: &Ctx, identity: &Identity, body: &[u8]) -> Reply {
    if identity.user.role != "admin" {
        return error(403, "Only admins can add people");
    }
    #[derive(Deserialize)]
    struct NewUser {
        email: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        role: String,
        password: String,
    }
    let req: NewUser = match body_json(body) {
        Ok(req) => req,
        Err(reply) => return reply,
    };
    if let Err(e) = auth::hash_password(&req.password) {
        return error(400, e);
    }
    let root = ctx.config.data_dir.join("workspaces").join("users");
    match block_on(tenancy::create_user(&identity.org.id, &req.email, &req.name, &req.role, &root)) {
        Ok((user, personal)) => match block_on(auth::set_password(&user.id, &req.password)) {
            Ok(()) => json_reply(200, json!({ "ok": true, "user": user, "personalWorkspace": personal.id })),
            Err(e) => error(400, e),
        },
        Err(e) => error(400, e),
    }
}

fn admin_create_workspace(ctx: &Ctx, identity: &Identity, body: &[u8]) -> Reply {
    if identity.user.role != "admin" {
        return error(403, "Only admins can add shared workspaces");
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct NewWorkspace {
        name: String,
        #[serde(default)]
        member_role: String,
    }
    let req: NewWorkspace = match body_json(body) {
        Ok(req) => req,
        Err(reply) => return reply,
    };
    let folder = ctx.config.data_dir.join("workspaces").join("shared").join(uuid::Uuid::new_v4().simple().to_string());
    match block_on(tenancy::create_shared_workspace(&identity.org.id, &req.name, &folder, &req.member_role)) {
        Ok(workspace) => json_reply(200, json!({ "ok": true, "workspace": workspace })),
        Err(e) => error(400, e),
    }
}

// ── Ingest jobs ─────────────────────────────────────────────────────────

/// Tell everyone in the job's organization that a project's queue changed.
/// The event carries only the opaque project id; browsers re-read the queue
/// through the access-checked route.
fn notify_job(job_id: &str) {
    if let Ok(Some((project_id, _, users))) = block_on(jobs::job_audience(job_id)) {
        for user in users {
            events::emit(&user, "ingest-queue-changed", json!({ "projectId": project_id }));
        }
    }
}

fn notify_project(identity: &Identity, project_id: &str) {
    if let Ok(users) = block_on(jobs::org_user_ids(&identity.org.id)) {
        for user in users {
            events::emit(&user, "ingest-queue-changed", json!({ "projectId": project_id }));
        }
    }
}

/// Record an import's result in the project's activity, as the user who
/// queued it.
fn log_job_result(config: &ServerConfig, job_id: &str, status: &str, error_text: Option<&str>, written: &Value) {
    let Ok(Some(job)) = block_on(jobs::job_owner(job_id)) else { return };
    let Ok(Some(identity)) = block_on(tenancy::identity_for_user(&job.0)) else { return };
    let mut identity = identity;
    if let Ok(extra) = block_on(crate::commands::projects::access_entries(&identity)) {
        identity.workspaces.extend(extra);
    }
    let project = project_of(&identity, config, Path::new(&job.1));
    let name = job.2.rsplit('/').next().unwrap_or(&job.2).to_string();
    let pages = written.as_array().map(|a| a.len()).unwrap_or(0);
    let action = match status {
        "done" => "import.done",
        "cancelled" => "import.cancelled",
        _ => "import.failed",
    };
    activity(&identity, project.as_deref(), action, &name, json!({ "pages": pages, "error": error_text }));
    if status != "cancelled" {
        let title = if status == "done" { format!("Import finished: {name}") } else { format!("Import failed: {name}") };
        let body = if status == "done" { format!("{pages} wiki pages written.") } else { error_text.unwrap_or("").chars().take(200).collect() };
        block_on(collab::notify(&identity.user.id, "import", &title, &body, project.as_deref(), None, None));
    }
}

/// `GET /api/v1/ingest?projectPath=…` lists the queue; `POST` enqueues or
/// acts on it. Reading needs access to the project, changing it needs edit
/// rights.
fn ingest_route(ctx: &Ctx, identity: &Identity, body: &[u8]) -> Reply {
    let bctx = bridge::Ctx { identity, config: ctx.config };
    if ctx.method == Method::Get {
        let Some(project_path) = ctx.param("projectPath") else { return error(400, "projectPath is required") };
        if let Err(e) = bctx.check_path(&project_path, false) {
            return error(403, e);
        }
        return match block_on(jobs::list(&project_path)) {
            Ok((tasks, summary)) => json_reply(200, json!({ "ok": true, "tasks": tasks, "summary": summary })),
            Err(e) => error(500, e),
        };
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Act {
        action: String,
        #[serde(default)]
        project_id: String,
        project_path: String,
        #[serde(default)]
        files: Vec<jobs::NewFile>,
        #[serde(default)]
        ids: Vec<String>,
        #[serde(default)]
        sources: Vec<String>,
        #[serde(default)]
        direction: Option<String>,
    }
    let req: Act = match body_json(body) {
        Ok(req) => req,
        Err(reply) => return reply,
    };
    if let Err(e) = bctx.check_path(&req.project_path, true) {
        return error(403, e);
    }
    let result = if req.action == "enqueue" {
        if ctx.config.llm.is_none() {
            return error(503, "The server has no chat model configured, so it cannot build the wiki");
        }
        block_on(jobs::enqueue(&identity.user.id, &req.project_id, &req.project_path, &req.files)).map(|ids| {
            let project = project_of(identity, ctx.config, Path::new(&req.project_path));
            let names: Vec<&str> = req.files.iter().map(|f| f.source_path.rsplit('/').next().unwrap_or(&f.source_path)).collect();
            activity(identity, project.as_deref(), "import.queued", &names.join(", "), json!({ "files": names.len() }));
            json!({ "ids": ids })
        })
    } else {
        block_on(jobs::act(&req.project_path, &req.action, &req.ids, &req.sources, req.direction.as_deref()))
    };
    match result {
        Ok(mut value) => {
            notify_project(identity, &req.project_id);
            value["ok"] = json!(true);
            json_reply(200, value)
        }
        Err(e) => error(400, e),
    }
}

/// Routes only a worker may call. `None` lets the request continue as the
/// user the worker acts for (bridge, settings, model proxy).
fn worker_route(ctx: &Ctx, body: &[u8]) -> Option<Reply> {
    let path = ctx.path.as_str();
    if path == "/api/v1/llm/chat/completions" && ctx.method == Method::Post {
        return Some(proxy_llm(ctx, body, false));
    }
    if path == "/api/v1/llm/embeddings" && ctx.method == Method::Post {
        return Some(proxy_llm(ctx, body, true));
    }
    let rest = path.strip_prefix("/api/v1/worker/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    Some(match (&ctx.method, parts.as_slice()) {
        (Method::Post, ["claim"]) => {
            #[derive(Deserialize, Default)]
            #[serde(rename_all = "camelCase")]
            struct Claim {
                #[serde(default)]
                worker_id: String,
            }
            let req: Claim = serde_json::from_slice(body).unwrap_or_default();
            match block_on(jobs::claim(&req.worker_id)) {
                Ok(job) => {
                    if let Some(job) = &job {
                        notify_job(&job.id);
                    }
                    json_reply(200, json!({ "ok": true, "job": job }))
                }
                Err(e) => error(500, e),
            }
        }
        // The server's own MinerU for PDF imports, when it runs one.
        (Method::Post, ["mineru"]) => json_reply(200, json!({ "ok": true, "mineru": mineru::worker_config() })),
        (Method::Post, ["jobs", id, "heartbeat"]) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Heartbeat {
                worker_id: Option<String>,
                progress: Option<i32>,
            }
            let req: Heartbeat = match body_json(body) {
                Ok(req) => req,
                Err(reply) => return Some(reply),
            };
            match block_on(jobs::heartbeat(id, req.worker_id.as_deref(), req.progress)) {
                Ok(cancelled) => {
                    if req.progress.is_some() && !cancelled {
                        notify_job(id);
                    }
                    json_reply(200, json!({ "ok": true, "cancelled": cancelled }))
                }
                Err(e) => error(500, e),
            }
        }
        (Method::Post, ["jobs", id, "finish"]) => {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Finish {
                status: String,
                #[serde(default)]
                error: Option<String>,
                #[serde(default)]
                written_files: Value,
            }
            let req: Finish = match body_json(body) {
                Ok(req) => req,
                Err(reply) => return Some(reply),
            };
            match block_on(jobs::finish(id, &req.status, req.error.as_deref(), &req.written_files)) {
                Ok(()) => {
                    notify_job(id);
                    log_job_result(ctx.config, id, &req.status, req.error.as_deref(), &req.written_files);
                    json_reply(200, json!({ "ok": true }))
                }
                Err(e) => error(500, e),
            }
        }
        // Managed connectors (python -m llmwiki.connector_worker).
        (Method::Post, ["connectors", "claim"]) => {
            #[derive(Deserialize, Default)]
            #[serde(rename_all = "camelCase")]
            struct Claim {
                #[serde(default)]
                worker_id: String,
            }
            let req: Claim = serde_json::from_slice(body).unwrap_or_default();
            match block_on(connectors::claim(&req.worker_id)) {
                Ok(Some((connector, secrets))) => json_reply(200, json!({ "ok": true, "connector": connector, "secrets": secrets })),
                Ok(None) => json_reply(200, json!({ "ok": true, "connector": null })),
                Err(e) => error(500, e),
            }
        }
        // A runner checking in with the kinds it runs (its catalog); its heartbeat.
        (Method::Post, ["connectors", "hello"]) => {
            #[derive(Deserialize, Default)]
            #[serde(rename_all = "camelCase")]
            struct Hello {
                #[serde(default)]
                worker_id: String,
                #[serde(default)]
                kinds: Value,
                #[serde(default)]
                info: Value,
            }
            let req: Hello = serde_json::from_slice(body).unwrap_or_default();
            match block_on(connectors::runner_hello(&req.worker_id, &req.kinds, &req.info)) {
                Ok(()) => json_reply(200, json!({ "ok": true })),
                Err(e) => error(400, e),
            }
        }
        (Method::Post, ["connectors", "probes", "claim"]) => {
            #[derive(Deserialize, Default)]
            #[serde(rename_all = "camelCase")]
            struct Claim {
                #[serde(default)]
                worker_id: String,
            }
            let req: Claim = serde_json::from_slice(body).unwrap_or_default();
            match block_on(connectors::probe_claim(&req.worker_id)) {
                Ok(probe) => json_reply(200, json!({ "ok": true, "probe": probe })),
                Err(e) => error(500, e),
            }
        }
        (Method::Post, ["connectors", "probes", id, "finish"]) => {
            #[derive(Deserialize)]
            struct Finish {
                ok: bool,
                #[serde(default)]
                result: Value,
                #[serde(default)]
                error: Option<String>,
            }
            let req: Finish = match body_json(body) {
                Ok(req) => req,
                Err(reply) => return Some(reply),
            };
            match block_on(connectors::probe_finish(id, req.ok, &req.result, req.error.as_deref())) {
                Ok(()) => json_reply(200, json!({ "ok": true })),
                Err(e) => error(500, e),
            }
        }
        (Method::Post, ["connectors", id, "finish"]) => {
            #[derive(Deserialize)]
            struct Finish {
                ok: bool,
                #[serde(default)]
                error: Option<String>,
                #[serde(default)]
                summary: Value,
            }
            let req: Finish = match body_json(body) {
                Ok(req) => req,
                Err(reply) => return Some(reply),
            };
            match block_on(connectors::finish(id, req.ok, req.error.as_deref(), &req.summary)) {
                Ok(()) => json_reply(200, json!({ "ok": true })),
                Err(e) => error(500, e),
            }
        }
        _ => return None,
    })
}

// ── Projects ────────────────────────────────────────────────────────────

fn status_for(e: &str) -> u16 {
    if e.starts_with("Unknown project") {
        404
    } else if e.starts_with("Only the project owner") {
        403
    } else {
        400
    }
}

/// `/api/v1/projects…`
fn projects_route(ctx: &Ctx, identity: &Identity, rest: &str, body: &[u8]) -> Reply {
    use crate::commands::projects;
    let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
    let result: Result<Value, String> = match (&ctx.method, parts.as_slice()) {
        (Method::Get, []) => block_on(projects::list_for(identity)).map(|mut list| {
            list.extend(projects::workspace_projects(identity));
            json!({ "projects": list })
        }),
        (Method::Post, []) => {
            #[derive(Deserialize)]
            struct New {
                name: String,
                #[serde(default)]
                description: String,
                #[serde(default)]
                visibility: Option<String>,
            }
            match body_json::<New>(body) {
                Ok(req) => {
                    let root = ctx.config.data_dir.join("workspaces").join("projects");
                    block_on(projects::create(identity, &req.name, &req.description, req.visibility.as_deref().unwrap_or("private"), &root))
                        .map(|p| {
                            after_write(Path::new(&p.path), &identity.user.id);
                            activity(identity, Some(&p.id), "project.created", &p.name, json!({ "visibility": p.visibility }));
                            json!({ "project": p })
                        })
                }
                Err(reply) => return reply,
            }
        }
        (Method::Get, [id]) => match block_on(projects::get_for(identity, id)) {
            Ok(Some(p)) => Ok(json!({ "project": p })),
            Ok(None) => Err(format!("Unknown project: {id}")),
            Err(e) => Err(e),
        },
        (Method::Patch, [id]) => match body_json::<projects::ProjectUpdate>(body) {
            Ok(change) => {
                let summary = json!({ "name": change.name, "visibility": change.visibility, "description": change.description.is_some() });
                block_on(projects::update(identity, id, change)).map(|p| {
                    activity(identity, Some(id), "project.updated", &p.name, summary);
                    json!({ "project": p })
                })
            }
            Err(reply) => return reply,
        },
        (Method::Delete, [id]) => block_on(projects::archive(identity, id)).map(|_| {
            activity(identity, Some(id), "project.archived", id, json!({}));
            json!({ "archived": id })
        }),
        (Method::Get, [id, "members"]) => block_on(projects::members(identity, id)).map(|m| json!({ "members": m })),
        (Method::Get, [id, "activity"]) => match block_on(projects::get_for(identity, id)) {
            Ok(Some(_)) => {
                let before = ctx.param("before").and_then(|v| v.parse::<i64>().ok());
                block_on(admin::project_activity(id, 50, before)).map(|a| json!({ "activity": a }))
            }
            Ok(None) => Err(format!("Unknown project: {id}")),
            Err(e) => Err(e),
        },
        (Method::Post, [id, "members"]) => {
            #[derive(Deserialize)]
            struct Add {
                email: String,
                #[serde(default)]
                role: Option<String>,
            }
            match body_json::<Add>(body) {
                Ok(req) => block_on(projects::add_member(identity, id, &req.email, req.role.as_deref().unwrap_or("viewer"))).map(|m| {
                    activity(identity, Some(id), "member.added", &m.person.email, json!({ "role": m.role }));
                    let name = block_on(projects::get_for(identity, id)).ok().flatten().map(|p| p.name).unwrap_or_default();
                    let who = if identity.user.name.is_empty() { identity.user.email.clone() } else { identity.user.name.clone() };
                    block_on(collab::notify(
                        &m.person.id,
                        "share",
                        &format!("{who} shared “{name}” with you"),
                        &format!("You can {} it.", if m.role == "editor" { "edit" } else { "read" }),
                        Some(id),
                        None,
                        Some(&identity.user.id),
                    ));
                    json!({ "member": m })
                }),
                Err(reply) => return reply,
            }
        }
        (Method::Patch, [id, "members", user_id]) => {
            #[derive(Deserialize)]
            struct Role {
                role: String,
            }
            match body_json::<Role>(body) {
                Ok(req) => block_on(projects::set_member_role(identity, id, user_id, &req.role)).map(|_| {
                    activity(identity, Some(id), "member.role", user_id, json!({ "role": req.role }));
                    json!({})
                }),
                Err(reply) => return reply,
            }
        }
        (Method::Delete, [id, "members", user_id]) => block_on(projects::remove_member(identity, id, user_id)).map(|_| {
            let action = if *user_id == identity.user.id { "member.left" } else { "member.removed" };
            activity(identity, Some(id), action, user_id, json!({}));
            json!({})
        }),
        _ => return error(404, "Not found"),
    };
    match result {
        Ok(mut value) => {
            value["ok"] = json!(true);
            json_reply(200, value)
        }
        Err(e) => error(status_for(&e), e),
    }
}

// ── Settings store ──────────────────────────────────────────────────────

/// Settings that belong to the server; the browser sees placeholders that
/// route through the proxy, and cannot overwrite them.
const MANAGED_KEYS: &[&str] = &["llmConfig", "embeddingConfig", "searchApiConfig", "sourceIndexConfig", "apiServerConfig", "proxyConfig"];

fn managed_settings(ctx: &Ctx) -> serde_json::Map<String, Value> {
    // Workers reach the server on its internal address.
    let origin = if is_worker(ctx) {
        ctx.config.internal_url.clone().unwrap_or_else(|| format!("http://{}", ctx.config.bind.replace("0.0.0.0", "127.0.0.1")))
    } else {
        ctx.origin()
    };
    let mut out = serde_json::Map::new();
    if let Some(llm) = &ctx.config.llm {
        out.insert(
            "llmConfig".into(),
            json!({
                "provider": "custom",
                "apiKey": "managed-by-server",
                "model": llm.model,
                "ollamaUrl": "",
                "customEndpoint": format!("{origin}/api/v1/llm"),
                "apiMode": "chat_completions",
                "maxContextSize": llm.max_context_size.unwrap_or(128_000),
            }),
        );
    }
    if let Some(embedding) = &ctx.config.embedding {
        out.insert(
            "embeddingConfig".into(),
            json!({
                "enabled": true,
                "endpoint": format!("{origin}/api/v1/llm/embeddings"),
                "apiKey": "managed-by-server",
                "model": embedding.model,
            }),
        );
    }
    out.insert(
        "sourceIndexConfig".into(),
        json!({ "enabled": true, "postgresUrl": "managed by the server", "knowledgeGraph": ctx.config.knowledge_graph, "images": ctx.config.figures }),
    );
    out.insert(
        "searchApiConfig".into(),
        match &ctx.config.web_search {
            Some(search) => json!({ "provider": search.provider, "apiKey": "managed-by-server" }),
            None => json!({ "provider": "none", "apiKey": "" }),
        },
    );
    out
}

fn store_file(config: &ServerConfig, user_id: &str, name: &str) -> Option<PathBuf> {
    let safe = !name.is_empty()
        && name.len() <= 80
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.contains("..");
    safe.then(|| config.data_dir.join("settings").join(user_id).join(name))
}

/// Per-user settings live in Postgres so every server instance sees them.
/// A settings file from before is imported on first read.
async fn settings_get(user_id: &str, name: &str, legacy: &Path) -> Result<serde_json::Map<String, Value>, String> {
    let client = tenancy::schema_ready().await?;
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS llmwiki_user_settings (user_id text NOT NULL REFERENCES llmwiki_users(id) ON DELETE CASCADE, \
             name text NOT NULL, data text NOT NULL, updated_at timestamptz NOT NULL DEFAULT now(), PRIMARY KEY (user_id, name))",
        )
        .await
        .map_err(|e| format!("settings table: {e}"))?;
    let row = client
        .query_opt("SELECT data FROM llmwiki_user_settings WHERE user_id = $1 AND name = $2", &[&user_id, &name])
        .await
        .map_err(|e| format!("settings read: {e}"))?;
    let raw = match row {
        Some(row) => row.get::<_, String>(0),
        None => match std::fs::read_to_string(legacy) {
            Ok(raw) => {
                settings_put(user_id, name, &raw).await?;
                raw
            }
            Err(_) => return Ok(Default::default()),
        },
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

async fn settings_put(user_id: &str, name: &str, data: &str) -> Result<(), String> {
    let client = tenancy::schema_ready().await?;
    client
        .execute(
            "INSERT INTO llmwiki_user_settings (user_id, name, data) VALUES ($1, $2, $3) \
             ON CONFLICT (user_id, name) DO UPDATE SET data = EXCLUDED.data, updated_at = now()",
            &[&user_id, &name, &data],
        )
        .await
        .map_err(|e| format!("settings write: {e}"))?;
    Ok(())
}

fn store(ctx: &Ctx, identity: &Identity, name: &str, body: &[u8]) -> Reply {
    let Some(legacy) = store_file(ctx.config, &identity.user.id, name) else {
        return error(400, "Invalid settings name");
    };
    match ctx.method {
        Method::Get => match block_on(settings_get(&identity.user.id, name, &legacy)) {
            Ok(mut data) => {
                if name == "app-state.json" {
                    data.extend(managed_settings(ctx));
                }
                json_reply(200, json!({ "ok": true, "data": data }))
            }
            Err(e) => error(500, e),
        },
        Method::Put => {
            let mut data: serde_json::Map<String, Value> = match body_json(body) {
                Ok(data) => data,
                Err(reply) => return reply,
            };
            if name == "app-state.json" {
                for key in MANAGED_KEYS {
                    data.remove(*key);
                }
            }
            match block_on(settings_put(&identity.user.id, name, &Value::Object(data).to_string())) {
                Ok(()) => json_reply(200, json!({ "ok": true })),
                Err(e) => error(500, format!("Could not save settings: {e}")),
            }
        }
        _ => error(405, "Method not allowed"),
    }
}

// ── Files ───────────────────────────────────────────────────────────────

fn upload(ctx: &Ctx, identity: &Identity, body: &[u8]) -> Reply {
    let (Some(dir), Some(name)) = (ctx.param("dir"), ctx.param("name")) else {
        return error(400, "dir and name are required");
    };
    let name = Path::new(&name).file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
    if name.is_empty() || name.starts_with('.') {
        return error(400, "Invalid file name");
    }
    let bctx = bridge::Ctx { identity, config: ctx.config };
    let target = Path::new(&dir).join(&name);
    if let Err(e) = bctx.check_path(&target.to_string_lossy(), true) {
        return error(403, e);
    }
    // Keep existing files: "report.pdf" becomes "report (2).pdf".
    let mut final_path = target.clone();
    let stem = Path::new(&name).file_stem().and_then(|s| s.to_str()).unwrap_or("file").to_string();
    let ext = Path::new(&name).extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    let mut n = 2;
    while final_path.exists() && ctx.param("overwrite").as_deref() != Some("true") {
        final_path = Path::new(&dir).join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    let result = std::fs::create_dir_all(Path::new(&dir)).and_then(|_| std::fs::write(&final_path, body));
    if result.is_ok() {
        if let Some(access) = bctx.workspace_for(&final_path) {
            after_write(Path::new(&access.workspace.project_path), &identity.user.id);
            // Staging uploads (.uploads) are not interesting; files placed in a project are.
            if !final_path.to_string_lossy().contains("/.uploads/") {
                let name = final_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                activity(identity, Some(&access.workspace.id), "file.uploaded", &name, json!({ "bytes": body.len() }));
            }
        }
    }
    match result {
        Ok(()) => json_reply(200, json!({ "ok": true, "path": final_path.to_string_lossy(), "bytes": body.len() })),
        Err(e) => error(500, format!("Upload failed: {e}")),
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("md" | "txt" | "csv") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn file(ctx: &Ctx, identity: &Identity) -> Reply {
    let Some(path) = ctx.param("path") else {
        return error(400, "path is required");
    };
    let bctx = bridge::Ctx { identity, config: ctx.config };
    if let Err(e) = bctx.check_path(&path, false) {
        return error(403, e);
    }
    if let Some(access) = bctx.workspace_for(Path::new(&path)) {
        before_project(Path::new(&access.workspace.project_path), &identity.user.id);
    }
    match std::fs::read(&path) {
        Ok(bytes) => {
            let kind = content_type(Path::new(&path));
            // Workspace files never run as pages on this origin.
            let mut extra = vec![Header::from_bytes("Content-Security-Policy", "sandbox; default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'").unwrap()];
            if kind.starts_with("text/html") || kind == "image/svg+xml" {
                extra.push(Header::from_bytes("Content-Disposition", "attachment").unwrap());
            }
            reply(200, bytes, kind, extra)
        }
        Err(_) => error(404, "File not found"),
    }
}

/// Version history of a project file (durable storage only):
/// `?path=…` lists versions; `?path=…&version=N` returns that version's bytes.
fn file_versions(ctx: &Ctx, identity: &Identity) -> Reply {
    let Some(st) = durable() else { return error(404, "File history needs durable storage (LLM_WIKI_STORAGE)") };
    let Some(path) = ctx.param("path") else { return error(400, "path is required") };
    let bctx = bridge::Ctx { identity, config: ctx.config };
    if let Err(e) = bctx.check_path(&path, false) {
        return error(403, e);
    }
    let Some(access) = bctx.workspace_for(Path::new(&path)) else { return error(403, "No access") };
    let root = PathBuf::from(&access.workspace.project_path);
    let root = root.canonicalize().unwrap_or(root);
    let abs = Path::new(&path);
    let Ok(rel) = abs.strip_prefix(&access.workspace.project_path) else { return error(400, "Path outside its project") };
    let rel = rel.to_string_lossy().replace('\\', "/");
    match ctx.param("version").and_then(|v| v.parse::<i32>().ok()) {
        Some(version) => match block_on(st.version_bytes(&root, &rel, version)) {
            Ok(bytes) => reply(
                200,
                bytes,
                content_type(abs),
                vec![Header::from_bytes("Content-Security-Policy", "sandbox; default-src 'none'").unwrap(), Header::from_bytes("Content-Disposition", "attachment").unwrap()],
            ),
            Err(e) => error(404, e),
        },
        None => match block_on(st.versions(&root, &rel)) {
            Ok(versions) => json_reply(200, json!({ "ok": true, "path": path, "versions": versions })),
            Err(e) => error(500, e),
        },
    }
}

fn static_file(ctx: &Ctx) -> Reply {
    if ctx.method != Method::Get && ctx.method != Method::Head {
        return error(405, "Method not allowed");
    }
    let relative = percent_decode(ctx.path.trim_start_matches('/'));
    let root = &ctx.config.web_dir;
    let candidate = bridge::normalize(&root.join(&relative)).filter(|p| p.starts_with(root) && p.is_file());
    let (path, cache) = match candidate {
        Some(path) => {
            let immutable = relative.starts_with("assets/");
            (path, if immutable { "public, max-age=31536000, immutable" } else { "no-cache" })
        }
        None => (root.join("index.html"), "no-cache"),
    };
    match std::fs::read(&path) {
        Ok(bytes) => reply(200, bytes, content_type(&path), vec![Header::from_bytes("Cache-Control", cache).unwrap()]),
        Err(_) => error(404, format!("The web app is not built: {} is missing", path.display())),
    }
}

// ── Web fetch (fetch_proxy.rs) ───────────────────────────────────────────

/// `GET /api/v1/fetch?url=…`: a public page's bytes, for the browser app
/// (which CORS stops from reading most sites). Sent as a download with the
/// page's status and type in `X-Upstream-*` headers, so a fetched HTML page
/// never runs on this origin.
fn fetch_url(ctx: &Ctx) -> Reply {
    let Some(url) = ctx.param("url").filter(|u| !u.trim().is_empty()) else {
        return error(400, "url is required");
    };
    match block_on(fetch_proxy::fetch(&url)) {
        Ok(page) => {
            let headers = [
                ("Content-Disposition", "attachment".to_string()),
                ("Content-Security-Policy", "sandbox; default-src 'none'".to_string()),
                ("Cache-Control", "no-store".to_string()),
                ("X-Upstream-Status", page.status.to_string()),
                ("X-Upstream-Content-Type", page.content_type.replace(['\r', '\n'], " ")),
                ("X-Upstream-Url", page.final_url.replace(['\r', '\n'], "")),
            ];
            let extra = headers.iter().filter_map(|(name, value)| Header::from_bytes(*name, value.as_bytes()).ok()).collect();
            reply(200, page.body, "application/octet-stream", extra)
        }
        Err(e) => error(502, e),
    }
}

// ── Model proxy ─────────────────────────────────────────────────────────

/// OpenAI-compatible base URL for the server's chat model.
fn llm_base(llm: &LlmConfig) -> Option<String> {
    let base = match llm.provider.as_str() {
        "openai" => "https://api.openai.com/v1".to_string(),
        "anthropic" => "https://api.anthropic.com/v1".to_string(),
        "google" => "https://generativelanguage.googleapis.com/v1beta/openai".to_string(),
        "ollama" => format!("{}/v1", llm.ollama_url.trim_end_matches('/')),
        "custom" | "minimax" => llm.custom_endpoint.trim_end_matches('/').trim_end_matches("/chat/completions").to_string(),
        _ => return None,
    };
    (!base.is_empty()).then_some(base)
}

/// Read side of a channel, so a streamed upstream body can be sent on.
struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn proxy_llm(ctx: &Ctx, body: &[u8], embeddings: bool) -> Reply {
    let mut payload: Value = match body_json(body) {
        Ok(v) => v,
        Err(reply) => return reply,
    };
    let openai_upstream = !embeddings && ctx.config.llm.as_ref().is_some_and(|l| l.provider == "openai");
    let (url, key, model) = if embeddings {
        let Some(cfg) = &ctx.config.embedding else { return error(503, "The server has no embedding model configured") };
        (cfg.endpoint.clone(), cfg.api_key.clone(), cfg.model.clone())
    } else {
        let Some(llm) = &ctx.config.llm else { return error(503, "The server has no chat model configured") };
        let Some(base) = llm_base(llm) else {
            return error(503, format!("Provider '{}' cannot be proxied; use an OpenAI-compatible provider", llm.provider));
        };
        (format!("{base}/chat/completions"), llm.api_key.clone(), llm.model.clone())
    };
    // The server decides which model is used and paid for.
    payload["model"] = Value::String(model);
    adapt_for_upstream(&mut payload, openai_upstream);
    let streaming = payload.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
    let (meta_tx, meta_rx) = std::sync::mpsc::channel::<Result<(u16, String), String>>();
    runtime().spawn(async move {
        let client = match crate::proxy::configure_http_client(reqwest::Client::builder()).build() {
            Ok(c) => c,
            Err(e) => {
                let _ = meta_tx.send(Err(e.to_string()));
                return;
            }
        };
        let mut request = client.post(&url).json(&payload);
        if !key.trim().is_empty() {
            request = request.bearer_auth(key.trim());
        }
        match request.send().await {
            Ok(mut response) => {
                let kind = response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/json")
                    .to_string();
                let _ = meta_tx.send(Ok((response.status().as_u16(), kind)));
                while let Ok(Some(chunk)) = response.chunk().await {
                    if tx.send(chunk.to_vec()).is_err() {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = meta_tx.send(Err(e.to_string()));
            }
        }
    });
    match meta_rx.recv_timeout(Duration::from_secs(120)) {
        Ok(Ok((status, kind))) => {
            let headers = vec![
                Header::from_bytes("Content-Type", kind.as_str()).unwrap(),
                Header::from_bytes("Cache-Control", "no-store").unwrap(),
            ];
            let reader: Box<dyn Read + Send> = Box::new(ChannelReader { rx, buf: Vec::new(), pos: 0 });
            let _ = streaming;
            Response::new(StatusCode(status), headers, reader, None, None)
        }
        Ok(Err(e)) => error(502, format!("Model request failed: {e}")),
        Err(_) => error(504, "Model did not respond"),
    }
}

/// The browser speaks generic OpenAI-compatible chat. OpenAI's current models
/// reject `max_tokens` and want `max_completion_tokens`, which the desktop
/// app sends when it knows the provider is OpenAI.
fn adapt_for_upstream(payload: &mut Value, openai: bool) {
    if !openai {
        return;
    }
    if let Some(obj) = payload.as_object_mut() {
        if let Some(max) = obj.remove("max_tokens") {
            obj.entry("max_completion_tokens").or_insert(max);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_upstream_gets_max_completion_tokens() {
        let mut body = json!({"model": "m", "max_tokens": 900, "messages": []});
        adapt_for_upstream(&mut body, true);
        assert_eq!(body["max_completion_tokens"], 900);
        assert!(body.get("max_tokens").is_none());
        let mut other = json!({"max_tokens": 900});
        adapt_for_upstream(&mut other, false);
        assert_eq!(other["max_tokens"], 900, "other providers keep max_tokens");
    }

    #[test]
    fn decode_and_store_names() {
        assert_eq!(percent_decode("%2FUsers%2Fa%20b+c"), "/Users/a b c");
        let config = ServerConfig { data_dir: PathBuf::from("/data"), ..Default::default() };
        assert!(store_file(&config, "u1", "app-state.json").is_some());
        assert!(store_file(&config, "u1", "../u2/app-state.json").is_none());
        assert!(store_file(&config, "u1", "a/b.json").is_none());
    }

    #[test]
    fn proxy_bases_by_provider() {
        let llm = |provider: &str, custom: &str| LlmConfig {
            provider: provider.into(),
            custom_endpoint: custom.into(),
            ollama_url: "http://localhost:11434/".into(),
            ..serde_json::from_value(json!({"provider": "openai"})).unwrap()
        };
        assert_eq!(llm_base(&llm("openai", "")).unwrap(), "https://api.openai.com/v1");
        assert_eq!(llm_base(&llm("custom", "https://router.example/v1/chat/completions")).unwrap(), "https://router.example/v1");
        assert_eq!(llm_base(&llm("ollama", "")).unwrap(), "http://localhost:11434/v1");
        assert!(llm_base(&llm("claude-code", "")).is_none());
    }

    #[test]
    fn managed_settings_hide_keys() {
        let config = ServerConfig {
            llm: Some(serde_json::from_value(json!({"provider": "openai", "apiKey": "sk-secret", "model": "gpt-x"})).unwrap()),
            embedding: Some(serde_json::from_value(json!({"enabled": true, "endpoint": "https://api.openai.com/v1/embeddings", "apiKey": "sk-secret", "model": "e"})).unwrap()),
            ..Default::default()
        };
        let ctx = Ctx { method: Method::Get, path: "/".into(), query: String::new(), headers: vec![("host".into(), "wiki.example".into())], config: &config };
        let managed = Value::Object(managed_settings(&ctx)).to_string();
        assert!(!managed.contains("sk-secret"));
        assert!(managed.contains("http://wiki.example/api/v1/llm"));
    }

    #[test]
    fn cross_site_writes_are_refused() {
        let config = ServerConfig::default();
        let ctx = |origin: Option<&str>| Ctx {
            method: Method::Post,
            path: "/api/v1/bridge".into(),
            query: String::new(),
            headers: [("host".to_string(), "wiki.example".to_string())]
                .into_iter()
                .chain(origin.map(|o| ("origin".to_string(), o.to_string())))
                .collect(),
            config: &config,
        };
        assert!(ctx(None).same_origin());
        assert!(ctx(Some("https://wiki.example")).same_origin());
        assert!(!ctx(Some("https://evil.example")).same_origin());
    }
}
