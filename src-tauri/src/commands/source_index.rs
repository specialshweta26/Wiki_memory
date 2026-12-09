//! Raw-source passage index in Postgres + pgvector.
//!
//! Wiki pages are LLM-written summaries; a 500 KB textbook becomes a few KB of
//! wiki text, so detailed questions cannot be answered from the wiki alone.
//! This module indexes the full extracted text of every file under
//! `raw/sources/` as structure-aware chunks (heading path + page range),
//! embeds them with the configured embedding model, and stores them in
//! Postgres with pgvector plus a generated full-text `tsvector`.
//!
//! Query time runs a hybrid search (vector cosine + full-text, fused with
//! Reciprocal Rank Fusion), widens each hit to neighbouring chunks of the same
//! document, and returns spans sized to an evidence budget, titled with file,
//! section and pages so answers can cite them.
//!
//! Everything here is optional: when the index is disabled, unreachable, or a
//! project has no indexed sources, callers fall back to the keyword passage
//! scan in `agent::tools::search_sources`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_postgres::{Client, NoTls};
use walkdir::WalkDir;

use crate::agent::tools::{
    is_hidden_rel, is_public_read_rel, normalize_rel_path, read_source_text, relative_to_project,
    safe_project_join, source_query_term_list, split_source_passages, stem_source_word, trim_text,
};
use crate::agent::types::AgentReference;
use crate::commands::search::{
    fetch_embedding_batch, fetch_embedding_with_retry, resolve_query_embedding,
    supports_embedding_batch, SearchEmbeddingConfig,
};

use super::chunk_clean::CHUNKER_VERSION;

const STORE_KEY: &str = "sourceIndexConfig";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK_TARGET_CHARS: usize = 1_200;
const CHUNK_MAX_CHARS: usize = 2_000;
// A heading closes the current chunk once it holds this much body text, so
// chunks rarely straddle sections and keep an accurate heading path.
const CHUNK_MIN_SECTION_CHARS: usize = 120;
const MAX_EMBED_INPUT_CHARS: usize = 6_000;
const EMBED_BATCH_SIZE: usize = 32;
const INSERT_BATCH_SIZE: usize = 50;
const RRF_K: f64 = 60.0;
const PREFERRED_SOURCE_BOOST: f64 = 1.3;
const MAX_SPAN_CHARS: usize = 9_000;
const MAX_INDEX_FILES: usize = 10_000;

const SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS llmwiki_source_documents (
    project_key     text        NOT NULL,
    source_path     text        NOT NULL,
    content_hash    text        NOT NULL,
    embedding_model text        NOT NULL,
    dims            integer     NOT NULL,
    chunk_count     integer     NOT NULL,
    indexed_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, source_path)
);
CREATE TABLE IF NOT EXISTS llmwiki_source_chunks (
    id              bigserial PRIMARY KEY,
    project_key     text    NOT NULL,
    source_path     text    NOT NULL,
    chunk_index     integer NOT NULL,
    heading_path    text    NOT NULL DEFAULT '',
    page_start      integer,
    page_end        integer,
    content         text    NOT NULL,
    embedding_model text    NOT NULL,
    dims            integer NOT NULL,
    embedding       vector  NOT NULL,
    tsv             tsvector GENERATED ALWAYS AS (to_tsvector('simple', content)) STORED
);
-- Image passages: kind = 'image', media_path = project-relative image file.
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'text';
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS media_path text;
-- wiki and raw sources share this table. document_type is 'source' (default), 'wiki', or 'image'.
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS document_type text NOT NULL DEFAULT 'source';
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS title text NOT NULL DEFAULT '';
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS provenance text NOT NULL DEFAULT '';
ALTER TABLE llmwiki_source_documents ADD COLUMN IF NOT EXISTS document_type text NOT NULL DEFAULT 'source';
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_type ON llmwiki_source_chunks (project_key, document_type);
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_doc
    ON llmwiki_source_chunks (project_key, source_path, chunk_index);
-- Slowly-changing history (SCD Type 2): this table holds current rows only;
-- rows replaced by a later revision move to llmwiki_source_chunks_history
-- with their validity window, embeddings included, so the past stays
-- searchable. Deleting a source is a real delete (right to erasure).
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS content_hash text GENERATED ALWAYS AS (md5(content)) STORED;
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS revision integer NOT NULL DEFAULT 1;
ALTER TABLE llmwiki_source_chunks ADD COLUMN IF NOT EXISTS valid_from timestamptz NOT NULL DEFAULT now();
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_hash ON llmwiki_source_chunks (project_key, source_path, content_hash);
CREATE TABLE IF NOT EXISTS llmwiki_source_chunks_history (LIKE llmwiki_source_chunks INCLUDING DEFAULTS INCLUDING GENERATED);
ALTER TABLE llmwiki_source_chunks_history ADD COLUMN IF NOT EXISTS valid_to timestamptz NOT NULL DEFAULT now();
ALTER TABLE llmwiki_source_chunks_history ADD COLUMN IF NOT EXISTS retired_revision integer NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_history_doc
    ON llmwiki_source_chunks_history (project_key, source_path, revision, retired_revision);
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_history_tsv
    ON llmwiki_source_chunks_history USING gin (tsv);
ALTER TABLE llmwiki_source_documents ADD COLUMN IF NOT EXISTS revision integer NOT NULL DEFAULT 1;
-- Version of the chunking pipeline that produced the current passages.
ALTER TABLE llmwiki_source_documents ADD COLUMN IF NOT EXISTS chunker_version integer NOT NULL DEFAULT 1;
CREATE TABLE IF NOT EXISTS llmwiki_source_revisions (
    project_key    text        NOT NULL,
    source_path    text        NOT NULL,
    revision       integer     NOT NULL,
    content_hash   text        NOT NULL,
    effective_from text,
    created_at     timestamptz NOT NULL DEFAULT now(),
    added          integer     NOT NULL DEFAULT 0,
    retired        integer     NOT NULL DEFAULT 0,
    kept           integer     NOT NULL DEFAULT 0,
    changes        jsonb       NOT NULL DEFAULT '{}'::jsonb,
    PRIMARY KEY (project_key, source_path, revision)
);
-- Documents indexed before revision tracking: record their first revision.
INSERT INTO llmwiki_source_revisions (project_key, source_path, revision, content_hash, created_at, added, kept)
SELECT d.project_key, d.source_path, d.revision, d.content_hash, d.indexed_at, d.chunk_count, 0
FROM llmwiki_source_documents d
WHERE NOT EXISTS (SELECT 1 FROM llmwiki_source_revisions r WHERE r.project_key = d.project_key AND r.source_path = d.source_path)
ON CONFLICT DO NOTHING;
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_tsv
    ON llmwiki_source_chunks USING gin (tsv);
"#;

// ── Configuration ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceIndexConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub postgres_url: String,
    /// Build the knowledge graph after each import (read by the frontend).
    #[serde(default)]
    pub knowledge_graph: bool,
    /// Describe figures with a vision model and index them as passages.
    #[serde(default)]
    pub images: bool,
    /// Optional hosted reranker applied to the fused candidates.
    #[serde(default)]
    pub reranker: Option<super::rerank::RerankerConfig>,
}

impl SourceIndexConfig {
    fn url(&self) -> Option<&str> {
        let url = self.postgres_url.trim();
        (self.enabled && !url.is_empty()).then_some(url)
    }
}

fn config_cell() -> &'static RwLock<Option<SourceIndexConfig>> {
    static CONFIG: OnceLock<RwLock<Option<SourceIndexConfig>>> = OnceLock::new();
    CONFIG.get_or_init(|| RwLock::new(None))
}

pub fn set_active_config(config: Option<SourceIndexConfig>) {
    if let Ok(mut guard) = config_cell().write() {
        *guard = config;
    }
}

/// The active config when the index is enabled and has a URL.
pub fn active_config() -> Option<SourceIndexConfig> {
    config_cell()
        .read()
        .ok()
        .and_then(|guard| guard.clone())
        .filter(|cfg| cfg.url().is_some())
}

/// Read `sourceIndexConfig` from the frontend's `app-state.json` store.
pub fn read_config_from_store(store_path: &Path) -> Option<SourceIndexConfig> {
    let raw = std::fs::read_to_string(store_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    serde_json::from_value(value.get(STORE_KEY)?.clone()).ok()
}

pub fn embedding_usable(cfg: &SearchEmbeddingConfig) -> bool {
    cfg.enabled && !cfg.endpoint.trim().is_empty() && !cfg.model.trim().is_empty()
}

// ── Connection ──────────────────────────────────────────────────────────

/// A pooled Postgres connection for one operation (a request, a job step).
/// It goes back to the pool when the last clone is dropped, and derefs to
/// `tokio_postgres::Client`. Transactions (`BEGIN … COMMIT`) on it are
/// private to that operation: no other request's statements can land inside
/// them, as they could when the whole process shared one connection.
pub(crate) type Db = Arc<Checkout>;

/// A pooled connection, counted per thread while it is held. Code that
/// checks out a second connection while still holding one can deadlock the
/// pool under load (every holder waiting for another connection), so such
/// nested checkouts are logged with where they happened.
pub(crate) struct Checkout {
    object: deadpool_postgres::Object,
    thread: std::thread::ThreadId,
}

thread_local! {
    static HELD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl std::ops::Deref for Checkout {
    type Target = deadpool_postgres::Object;
    fn deref(&self) -> &Self::Target {
        &self.object
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if std::thread::current().id() == self.thread {
            HELD.with(|held| held.set(held.get().saturating_sub(1)));
        }
    }
}

/// Log a nested checkout once per call stack (at most 50 distinct ones).
fn note_nested_checkout() {
    static SEEN: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let frames: Vec<&str> = trace
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("llm_wiki") && !l.contains("source_index::connect") && !l.contains("note_nested_checkout"))
        .take(6)
        .collect();
    let key = frames.join(" < ");
    let seen = SEEN.get_or_init(Default::default);
    let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 50 && seen.insert(key.clone()) {
        eprintln!("[db] nested connection checkout (can exhaust the pool under load): {key}");
    }
}

struct PoolEntry {
    url: String,
    pool: deadpool_postgres::Pool,
}

fn pool_cell() -> &'static std::sync::Mutex<Option<PoolEntry>> {
    static POOL: OnceLock<std::sync::Mutex<Option<PoolEntry>>> = OnceLock::new();
    POOL.get_or_init(|| std::sync::Mutex::new(None))
}

/// Connections per process (`LLM_WIKI_DB_POOL`, default 32). Size it to
/// Postgres `max_connections` divided by instances (or put PgBouncer in front).
fn pool_size() -> usize {
    pool_limits().main
}

/// Connections each pool may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLimits {
    pub main: usize,
    pub lock: usize,
    pub side: usize,
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// What the settings ask for: `LLM_WIKI_DB_POOL` (32), `LLM_WIKI_DB_LOCK_POOL`
/// (16), `LLM_WIKI_DB_SIDE_POOL` (4).
fn requested_pools() -> PoolLimits {
    PoolLimits {
        main: env_usize("LLM_WIKI_DB_POOL", 32).clamp(2, 1_000),
        lock: env_usize("LLM_WIKI_DB_LOCK_POOL", 16).clamp(1, 500),
        side: env_usize("LLM_WIKI_DB_SIDE_POOL", 4).clamp(1, 100),
    }
}

fn limits_cell() -> &'static OnceLock<PoolLimits> {
    static L: OnceLock<PoolLimits> = OnceLock::new();
    &L
}

/// The pools' sizes: fitted to the database at server start
/// (`fit_pools_to_database`), else as the settings ask.
pub fn pool_limits() -> PoolLimits {
    limits_cell().get().copied().unwrap_or_else(requested_pools)
}

/// This instance's share of the database's connections, and pools shrunk to
/// fit it. `max_connections` minus Postgres's reserved slots minus `reserve`
/// (admin tools, other apps), divided among `instances` servers. The lock
/// and side pools keep a few connections; the main pool takes the rest, at
/// least 4. The note is `None` when the request already fits.
pub fn plan_pools(max_connections: usize, reserved: usize, reserve: usize, instances: usize, requested: PoolLimits) -> (PoolLimits, Option<String>) {
    let share = max_connections.saturating_sub(reserved + reserve) / instances.max(1);
    let total = requested.main + requested.lock + requested.side;
    if total <= share {
        return (requested, None);
    }
    let side = requested.side.min(2.max(share / 16));
    let lock = requested.lock.min(4.max(share / 5));
    let main = share.saturating_sub(side + lock).max(4).min(requested.main);
    let fitted = PoolLimits { main, lock, side };
    let note = format!(
        "pools asked for {total} connections ({} + {} + {}), but this instance's share of Postgres is {share} \
         (max_connections {max_connections} - reserved {reserved} - reserve {reserve}, / {instances} instances); using {} + {} + {}",
        requested.main, requested.lock, requested.side, fitted.main, fitted.lock, fitted.side
    );
    (fitted, Some(note))
}

/// At server start: size the pools to this instance's share of Postgres
/// (`LLM_WIKI_DB_INSTANCES` servers, default 1; `LLM_WIKI_DB_RESERVE`
/// connections kept free, default 10). Returns what was decided.
pub async fn fit_pools_to_database(url: &str) -> Result<String, String> {
    let config: tokio_postgres::Config = url.parse().map_err(|err| format!("Invalid Postgres URL: {err}"))?;
    let (client, connection) = tokio::time::timeout(CONNECT_TIMEOUT, config.connect(NoTls))
        .await
        .map_err(|_| "Postgres did not answer".to_string())?
        .map_err(|err| format!("Postgres: {err}"))?;
    let driver = tokio::spawn(connection);
    let row = client
        .query_one("SELECT current_setting('max_connections')::int, current_setting('superuser_reserved_connections')::int", &[])
        .await
        .map_err(|err| format!("connection settings: {err}"));
    drop(client);
    let _ = driver.await;
    let row = row?;
    let (max, reserved): (i32, i32) = (row.get(0), row.get(1));
    let instances = env_usize("LLM_WIKI_DB_INSTANCES", 1).max(1);
    let reserve = env_usize("LLM_WIKI_DB_RESERVE", 10);
    let (limits, note) = plan_pools(max.max(0) as usize, reserved.max(0) as usize, reserve, instances, requested_pools());
    let _ = limits_cell().set(limits);
    Ok(note.unwrap_or_else(|| {
        format!(
            "pools {} + {} + {} connections fit this instance's share of Postgres (max_connections {max}, {instances} instance(s))",
            limits.main, limits.lock, limits.side
        )
    }))
}

/// How long a request waits for a free connection before failing.
const POOL_WAIT: Duration = Duration::from_secs(30);

/// The runtime that owns every pooled connection's socket and driver. A
/// connection must outlive whoever opened it: a request or a test running on
/// a short-lived runtime would otherwise take the connection down with it
/// while another operation is using it.
fn db_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("llm-wiki-db")
            .enable_all()
            .build()
            .expect("database runtime")
    })
}

/// Opens connections on `db_runtime`, whichever runtime asks.
struct DbRuntimeConnect;

impl deadpool_postgres::Connect for DbRuntimeConnect {
    fn connect(
        &self,
        config: &tokio_postgres::Config,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(Client, tokio::task::JoinHandle<()>), tokio_postgres::Error>> + Send + '_>> {
        let config = config.clone();
        Box::pin(async move {
            let opened = db_runtime().spawn(async move {
                let (client, connection) = config.connect(NoTls).await?;
                let driver = tokio::spawn(async move {
                    if let Err(err) = connection.await {
                        eprintln!("[db] Postgres connection closed: {err}");
                    }
                });
                Ok::<_, tokio_postgres::Error>((client, driver))
            });
            match opened.await {
                Ok(result) => result,
                Err(join) => std::panic::resume_unwind(join.into_panic()),
            }
        })
    }
}

fn make_pool(url: &str, size: usize) -> Result<deadpool_postgres::Pool, String> {
    use deadpool_postgres::{Hook, Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
    let config: tokio_postgres::Config = url.parse().map_err(|err| format!("Invalid Postgres URL: {err}"))?;
    // Each checkout drops connections whose driver died (e.g. its runtime
    // ended) and runs ROLLBACK, so a transaction an operation left open (an
    // early error return) can never leak into the next operation. Outside a
    // transaction it is a no-op.
    let manager = Manager::from_connect(config, DbRuntimeConnect, ManagerConfig { recycling_method: RecyclingMethod::Custom("ROLLBACK".into()) });
    Pool::builder(manager)
        .max_size(size)
        .runtime(Runtime::Tokio1)
        .wait_timeout(Some(POOL_WAIT))
        .create_timeout(Some(CONNECT_TIMEOUT))
        .recycle_timeout(Some(CONNECT_TIMEOUT))
        .post_create(Hook::async_fn(|client, _| {
            Box::pin(async move {
                // pgvector >= 0.8: keep returning rows when the project filter
                // removes HNSW candidates. Older versions ignore this setting.
                let _ = client.batch_execute("SET hnsw.iterative_scan = relaxed_order").await;
                Ok(())
            })
        }))
        .build()
        .map_err(|err| format!("Could not create the Postgres pool: {err}"))
}

/// Schemas already prepared, per database and module.
fn schemas_ready() -> &'static tokio::sync::Mutex<HashSet<String>> {
    static READY: OnceLock<tokio::sync::Mutex<HashSet<String>>> = OnceLock::new();
    READY.get_or_init(|| tokio::sync::Mutex::new(HashSet::new()))
}

/// Run a module's schema SQL (idempotent `CREATE … IF NOT EXISTS`) once per
/// database per process, instead of on every call: it used to cost several
/// DDL round trips on every request.
pub(crate) async fn ensure_once(client: &Client, module: &str, sql: &str) -> Result<(), tokio_postgres::Error> {
    let key = format!("{}\u{1f}{module}", active_config().and_then(|c| c.url().map(str::to_string)).unwrap_or_default());
    let mut ready = schemas_ready().lock().await;
    if ready.contains(&key) {
        return Ok(());
    }
    client.batch_execute(sql).await?;
    ready.insert(key);
    Ok(())
}

/// Per-project write locks: writes to one project are serialised (they
/// rewrite the same rows), writes to different projects run in parallel.
/// Transactions also take a Postgres advisory lock (`project_xact_lock`), so
/// the rule holds across server instances.
pub(crate) fn write_lock_for(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new())).lock().unwrap_or_else(|e| e.into_inner());
    if locks.len() > 10_000 {
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    locks.entry(key.to_string()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))).clone()
}

/// A project's write lock, held across every server that shares the
/// database: this process's mutex (so its own writers queue without each
/// taking a connection) and then a Postgres advisory lock, held in an open
/// transaction on a connection from a small pool of its own. Lock holders
/// never use up the pool their work needs, and a server that dies releases
/// its locks with its connections. Dropping the guard ends the transaction,
/// which releases the advisory lock.
///
/// The advisory key differs from `project_xact_lock`'s, which writers may
/// take inside their own transactions while holding this one.
pub(crate) struct ProjectWriteLock {
    _local: tokio::sync::OwnedMutexGuard<()>,
    held: Option<deadpool_postgres::Object>,
}

impl ProjectWriteLock {
    /// Whether other servers are kept out too (false without Postgres).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn shared(&self) -> bool {
        self.held.is_some()
    }
}

impl Drop for ProjectWriteLock {
    fn drop(&mut self) {
        if let Some(conn) = self.held.take() {
            db_runtime().spawn(async move {
                if let Err(err) = conn.batch_execute("ROLLBACK").await {
                    eprintln!("[db] releasing a project lock failed: {err}");
                }
            });
        }
    }
}

/// A lock connection while it waits for the advisory lock; see `project_write_lock`.
struct PendingLock(Option<deadpool_postgres::Object>);

impl Drop for PendingLock {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            db_runtime().spawn(async move {
                let _ = conn.cancel_token().cancel_query(tokio_postgres::NoTls).await;
                let _ = conn.batch_execute("ROLLBACK").await;
            });
        }
    }
}

/// Connections the lock pool may hold (`LLM_WIKI_DB_LOCK_POOL`, default 16):
/// how many projects one server can be writing to at once.
fn lock_pool_size() -> usize {
    pool_limits().lock
}

fn lock_pool(url: &str) -> Result<deadpool_postgres::Pool, String> {
    static POOL: OnceLock<std::sync::Mutex<Option<PoolEntry>>> = OnceLock::new();
    named_pool(&POOL, url, lock_pool_size())
}

/// One pool per URL in `cell`, made on first use and remade if the URL changes.
fn named_pool(cell: &'static OnceLock<std::sync::Mutex<Option<PoolEntry>>>, url: &str, size: usize) -> Result<deadpool_postgres::Pool, String> {
    let mut cell = cell.get_or_init(|| std::sync::Mutex::new(None)).lock().unwrap_or_else(|e| e.into_inner());
    match cell.as_ref() {
        Some(entry) if entry.url == url => Ok(entry.pool.clone()),
        _ => {
            let pool = make_pool(url, size)?;
            *cell = Some(PoolEntry { url: url.to_string(), pool: pool.clone() });
            Ok(pool)
        }
    }
}

/// A connection from a small pool of its own (`LLM_WIKI_DB_SIDE_POOL`,
/// default 4) for quick bookkeeping done on every request, such as the
/// shared request limit: it never waits behind requests holding the main
/// pool. `None` without Postgres or when no connection comes within `wait`.
pub(crate) async fn side_client(wait: Duration) -> Option<deadpool_postgres::Object> {
    static POOL: OnceLock<std::sync::Mutex<Option<PoolEntry>>> = OnceLock::new();
    let url = active_config()?.url()?.to_string();
    let size = pool_limits().side;
    let pool = named_pool(&POOL, &url, size).ok()?;
    pool.timeout_get(&deadpool_postgres::Timeouts { wait: Some(wait), create: Some(wait.max(CONNECT_TIMEOUT)), recycle: Some(wait) }).await.ok()
}

/// Take `key`'s write lock (see `ProjectWriteLock`). Without Postgres, or if
/// the database can't be reached, only this process is kept out; the write
/// that follows needs the database anyway and reports that error itself.
pub(crate) async fn project_write_lock(key: &str) -> ProjectWriteLock {
    let local = write_lock_for(key).lock_owned().await;
    let held = match active_config().and_then(|cfg| cfg.url().map(str::to_string)) {
        None => None,
        Some(url) => {
            let take = async {
                let conn = lock_pool(&url)?.get().await.map_err(|err| format!("lock connection: {err}"))?;
                conn.batch_execute("BEGIN").await.map_err(|err| err.to_string())?;
                // Cancel-safe: if this wait is dropped (a request timed out or
                // its client left), the queued lock request is cancelled and
                // the transaction rolled back, instead of the lock being taken
                // later by a connection nobody holds.
                let mut pending = PendingLock(Some(conn));
                let conn = pending.0.as_ref().expect("connection");
                conn.execute("SELECT pg_advisory_xact_lock(hashtextextended($1, 11))", &[&key]).await.map_err(|err| err.to_string())?;
                Ok::<_, String>(pending.0.take().expect("connection"))
            };
            match take.await {
                Ok(conn) => Some(conn),
                Err(err) => {
                    eprintln!("[db] project lock for {key} is local only: {err}");
                    None
                }
            }
        }
    };
    ProjectWriteLock { _local: local, held }
}

/// Inside a transaction: hold the project's advisory lock until it ends.
pub(crate) async fn project_xact_lock(client: &Client, key: &str) -> Result<(), tokio_postgres::Error> {
    client.execute("SELECT pg_advisory_xact_lock(hashtextextended($1, 7))", &[&key]).await.map(|_| ())
}

fn ensured_dims() -> &'static std::sync::Mutex<BTreeSet<(String, i32)>> {
    static DIMS: OnceLock<std::sync::Mutex<BTreeSet<(String, i32)>>> = OnceLock::new();
    DIMS.get_or_init(|| std::sync::Mutex::new(BTreeSet::new()))
}

async fn connect(url: &str) -> Result<Db, String> {
    let pool = {
        let mut cell = pool_cell().lock().unwrap_or_else(|e| e.into_inner());
        match cell.as_ref() {
            Some(entry) if entry.url == url => entry.pool.clone(),
            _ => {
                let pool = make_pool(url, pool_size())?;
                *cell = Some(PoolEntry { url: url.to_string(), pool: pool.clone() });
                pool
            }
        }
    };
    if HELD.with(|held| held.get()) > 0 && std::env::var_os("LLM_WIKI_DB_NESTED_LOG").is_some() {
        note_nested_checkout();
    }
    let object = pool.get().await.map_err(|err| format!("Could not connect to Postgres: {err}"))?;
    let thread = std::thread::current().id();
    HELD.with(|held| held.set(held.get() + 1));
    let client = Arc::new(Checkout { object, thread });
    ensure_once(&client, "source_index", SCHEMA_SQL)
        .await
        .map_err(|err| format!("Could not prepare source index schema (is pgvector installed?): {err}"))?;
    Ok(client)
}

/// Pool use, for health checks and metrics: (size, available, waiting).
pub(crate) fn pool_status() -> Option<(usize, usize, usize)> {
    let cell = pool_cell().lock().ok()?;
    let status = cell.as_ref()?.pool.status();
    Some((status.size, status.available, status.waiting))
}

pub(crate) async fn active_client() -> Result<Db, String> {
    let cfg = active_config().ok_or_else(|| "Source index is not enabled".to_string())?;
    connect(cfg.url().unwrap_or_default()).await
}

/// Vector expression and cast type for a dimension. HNSW supports `vector`
/// up to 2,000 dims and `halfvec` up to 4,000; larger vectors are scanned.
fn vector_cast(dims: i32) -> (String, String) {
    if dims <= 2_000 {
        (format!("embedding::vector({dims})"), format!("vector({dims})"))
    } else if dims <= 4_000 {
        (format!("embedding::halfvec({dims})"), format!("halfvec({dims})"))
    } else {
        ("embedding".to_string(), "vector".to_string())
    }
}

pub(crate) async fn ensure_vector_index(client: &Client, url: &str, dims: i32) -> Result<(), String> {
    let key = (url.to_string(), dims);
    if ensured_dims().lock().map(|set| set.contains(&key)).unwrap_or(false) {
        return Ok(());
    }
    if dims <= 4_000 {
        let (expr, _) = vector_cast(dims);
        let ops = if dims <= 2_000 { "vector_cosine_ops" } else { "halfvec_cosine_ops" };
        let sql = format!(
            "CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_hnsw_{dims} ON llmwiki_source_chunks \
             USING hnsw (({expr}) {ops}) WHERE dims = {dims}"
        );
        client
            .batch_execute(&sql)
            .await
            .map_err(|err| format!("Could not create vector index for {dims} dims: {err}"))?;
    }
    if let Ok(mut set) = ensured_dims().lock() {
        set.insert(key);
    }
    Ok(())
}

/// An HNSW index on one table's embeddings of one size (memories, kept
/// messages), so a vector search reads the nearest rows instead of every row
/// of the project. Partial on `dims`, like the passages' index.
///
/// Building it on a large table takes minutes (3 minutes for 88k memories),
/// so the first search that needs it starts the build in the background and
/// goes on without it; searches use it once it exists. Never fails a search.
pub(crate) async fn ensure_embedding_index(_client: &Client, table: &str, dims: i32) -> Result<(), String> {
    static STARTED: OnceLock<std::sync::Mutex<BTreeSet<(String, i32)>>> = OnceLock::new();
    let started = STARTED.get_or_init(|| std::sync::Mutex::new(BTreeSet::new()));
    let key = (table.to_string(), dims);
    if dims <= 0 || dims > 4_000 {
        return Ok(());
    }
    match started.lock() {
        Ok(mut set) if !set.contains(&key) => {
            set.insert(key.clone());
        }
        _ => return Ok(()),
    }
    let (expr, _) = vector_cast(dims);
    let ops = if dims <= 2_000 { "vector_cosine_ops" } else { "halfvec_cosine_ops" };
    // Serial build with a modest buffer: a parallel build's shared memory can
    // exceed a container's /dev/shm and fail.
    let sql = format!(
        "BEGIN; SET LOCAL maintenance_work_mem = '256MB'; SET LOCAL max_parallel_maintenance_workers = 0; \
         CREATE INDEX IF NOT EXISTS {table}_hnsw_{dims} ON {table} USING hnsw (({expr}) {ops}) WHERE dims = {dims}; COMMIT;"
    );
    let table = table.to_string();
    db_runtime().spawn(async move {
        let started_at = std::time::Instant::now();
        let built = match active_client().await {
            Ok(client) => client.batch_execute(&sql).await.map_err(|err| err.to_string()),
            Err(err) => Err(err),
        };
        match built {
            Ok(()) if started_at.elapsed().as_secs() >= 5 => {
                eprintln!("[index] vector index on {table} ({dims} dims) built in {}s", started_at.elapsed().as_secs())
            }
            Ok(()) => {}
            Err(err) => {
                eprintln!("[index] vector index on {table} ({dims} dims) failed: {err}");
                // Let a later search try again.
                if let Some(set) = STARTED.get() {
                    if let Ok(mut set) = set.lock() {
                        set.remove(&(table.clone(), dims));
                    }
                }
            }
        }
    });
    Ok(())
}

/// The nearest rows of `table` (ids) to the query vector `$q`, closest first,
/// at least `min_similarity` similar. Written so the HNSW index of
/// `ensure_embedding_index` serves it: the sort is on the indexed expression
/// with `dims` fixed, and the similarity cut is applied after the index scan
/// (inside the scan, a row of another size could be cast before its `dims`
/// is checked). `base` filters the table; `model` and `q` name parameters.
pub(crate) fn nearest_sql(table: &str, base: &str, model: usize, q: usize, dims: i32, min_similarity: f64, limit: i64) -> String {
    let (expr, cast) = vector_cast(dims);
    format!(
        "SELECT id FROM (SELECT id, {expr} <=> ${q}::text::{cast} AS distance FROM {table} \
         WHERE {base} AND embedding_model = ${model} AND dims = {dims} \
         ORDER BY {expr} <=> ${q}::text::{cast} LIMIT {limit}) nearest \
         WHERE 1 - distance >= {min_similarity} ORDER BY distance"
    )
}

pub fn project_key(project_path: &str) -> String {
    project_path.replace('\\', "/").trim_end_matches('/').to_string()
}

pub(crate) fn vector_literal(values: &[f32]) -> String {
    let mut out = String::with_capacity(values.len() * 10 + 2);
    out.push('[');
    for (i, value) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&value.to_string());
    }
    out.push(']');
    out
}

// ── Chunking ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceChunk {
    pub index: usize,
    pub heading_path: String,
    pub page_start: Option<i32>,
    pub page_end: Option<i32>,
    pub content: String,
}

fn page_marker(line: &str) -> Option<i32> {
    let rest = line.trim().trim_start_matches('#').trim();
    let lower = rest.to_ascii_lowercase();
    let number = lower.strip_prefix("page")?.trim();
    (!number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        .then(|| number.parse().ok())
        .flatten()
}

fn heading(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim_start();
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.starts_with(' ') {
        return None;
    }
    let title = rest
        .replace("**", "")
        .replace("__", "")
        .trim()
        .trim_end_matches('#')
        .trim()
        .to_string();
    (!title.is_empty()).then_some((level, title))
}

/// Split extracted document text into structure-aware chunks. Chunks break at
/// headings and paragraph ends near `CHUNK_TARGET_CHARS`, carry the heading
/// path that was active when they started, and track page ranges from
/// `## Page N` markers emitted by the PDF extractor.
pub fn chunk_source_text(text: &str) -> Vec<SourceChunk> {
    let prepared = super::chunk_clean::prepare_text(text);
    super::chunk_clean::merge_small_chunks(chunk_prepared_text(&prepared), CHUNK_MAX_CHARS)
}

fn chunk_prepared_text(text: &str) -> Vec<SourceChunk> {
    struct Builder {
        chunks: Vec<SourceChunk>,
        buf: String,
        /// Whether `buf` holds body text (not only heading lines). While it
        /// does not, later headings and page markers re-label the chunk.
        has_body: bool,
        heading_path: String,
        page_start: Option<i32>,
    }
    impl Builder {
        fn flush(&mut self, page_end: Option<i32>) {
            let owned = std::mem::take(&mut self.buf);
            self.has_body = false;
            let content = owned.trim();
            if content.chars().any(char::is_alphanumeric) {
                if let Some(parts) = table_chunks(content, CHUNK_TARGET_CHARS) {
                    for piece in parts {
                        if piece.chars().any(char::is_alphanumeric) {
                            self.push(piece, page_end);
                        }
                    }
                } else if content.chars().count() > CHUNK_MAX_CHARS {
                    for (start, end) in split_source_passages(content, CHUNK_TARGET_CHARS) {
                        let piece = content[start..end].trim();
                        if piece.chars().any(char::is_alphanumeric) {
                            self.push(piece.to_string(), page_end);
                        }
                    }
                } else {
                    self.push(content.to_string(), page_end);
                }
            }
        }
        fn push(&mut self, content: String, page_end: Option<i32>) {
            let index = self.chunks.len();
            self.chunks.push(SourceChunk {
                index,
                heading_path: self.heading_path.clone(),
                page_start: self.page_start.or(page_end),
                page_end: page_end.or(self.page_start),
                content,
            });
        }
    }
    fn path_of(headings: &[(usize, String)]) -> String {
        headings
            .iter()
            .map(|(_, title)| title.as_str())
            .collect::<Vec<_>>()
            .join(" › ")
    }

    let mut builder = Builder {
        chunks: Vec::new(),
        buf: String::new(),
        has_body: false,
        heading_path: String::new(),
        page_start: None,
    };
    let mut headings: Vec<(usize, String)> = Vec::new();
    let mut current_page: Option<i32> = None;

    for line in text.lines() {
        if let Some(page) = page_marker(line) {
            current_page = Some(page);
            if !builder.has_body {
                builder.page_start = current_page;
            }
            continue;
        }
        if let Some((level, title)) = heading(line) {
            // Sections (levels 1-3) always start a new passage, so a revision
            // that edits one section changes only that section's passages.
            if builder.has_body && (level <= 3 || builder.buf.trim().chars().count() >= CHUNK_MIN_SECTION_CHARS) {
                builder.flush(current_page);
            }
            headings.retain(|(existing, _)| *existing < level);
            headings.push((level, title));
            if !builder.has_body {
                builder.heading_path = path_of(&headings);
                builder.page_start = current_page;
            }
            builder.buf.push_str(line.trim());
            builder.buf.push('\n');
            continue;
        }
        let blank = line.trim().is_empty();
        if !blank && !builder.has_body {
            builder.has_body = true;
            if builder.buf.trim().is_empty() {
                builder.heading_path = path_of(&headings);
                builder.page_start = current_page;
            }
        }
        builder.buf.push_str(line);
        builder.buf.push('\n');
        let len = builder.buf.chars().count();
        if (blank && len >= CHUNK_TARGET_CHARS) || len >= CHUNK_MAX_CHARS * 2 {
            builder.flush(current_page);
        }
    }
    builder.flush(current_page);
    builder.chunks
}

fn is_markdown_row(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('|') && trimmed.matches('|').count() >= 2
}

fn is_markdown_separator(line: &str) -> bool {
    let trimmed = line.trim().trim_matches('|');
    !trimmed.is_empty()
        && trimmed.chars().all(|ch| matches!(ch, '-' | ':' | ' ' | '|'))
        && trimmed.contains('-')
}

/// Split a passage that contains a markdown table so every piece repeats the
/// header and separator. Returns `None` when there is no table. Prose around
/// the table is kept as its own pieces.
pub(crate) fn table_chunks(content: &str, target: usize) -> Option<Vec<String>> {
    let lines: Vec<&str> = content.lines().collect();
    let mut index = 0;
    let mut parts = Vec::new();
    let mut saw_table = false;
    while index < lines.len() {
        let starts_table = is_markdown_row(lines[index])
            && index + 1 < lines.len()
            && is_markdown_separator(lines[index + 1]);
        if !starts_table {
            let start = index;
            while index < lines.len() {
                let next_table = is_markdown_row(lines[index])
                    && index + 1 < lines.len()
                    && is_markdown_separator(lines[index + 1]);
                if next_table {
                    break;
                }
                index += 1;
            }
            let prose = lines[start..index].join("\n");
            let prose = prose.trim();
            if !prose.is_empty() {
                if prose.chars().count() > CHUNK_MAX_CHARS {
                    for (start, end) in split_source_passages(prose, target) {
                        let piece = prose[start..end].trim();
                        if !piece.is_empty() {
                            parts.push(piece.to_string());
                        }
                    }
                } else {
                    parts.push(prose.to_string());
                }
            }
            continue;
        }
        saw_table = true;
        let header = lines[index];
        let separator = lines[index + 1];
        index += 2;
        let mut rows: Vec<&str> = Vec::new();
        let header_len = header.chars().count() + separator.chars().count() + 2;
        let mut size = header_len;
        while index < lines.len() && is_markdown_row(lines[index]) {
            let row_len = lines[index].chars().count() + 1;
            if !rows.is_empty() && size + row_len > target.max(header_len + row_len) {
                parts.push(format!("{header}\n{separator}\n{}", rows.join("\n")));
                rows.clear();
                size = header_len;
            }
            rows.push(lines[index]);
            size += row_len;
            index += 1;
        }
        if !rows.is_empty() {
            parts.push(format!("{header}\n{separator}\n{}", rows.join("\n")));
        }
    }
    saw_table.then_some(parts)
}

/// `sources:` entries in wiki frontmatter, used as provenance on each chunk.
pub(crate) fn frontmatter_sources(content: &str) -> Vec<String> {
    let normalized = content.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return Vec::new();
    };
    let Some(end) = rest.find("\n---") else {
        return Vec::new();
    };
    let lines: Vec<&str> = rest[..end].lines().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some(value) = lines[index].trim().strip_prefix("sources:") else {
            index += 1;
            continue;
        };
        let value = value.trim();
        if value.starts_with('[') && value.ends_with(']') {
            for item in value[1..value.len() - 1].split(',') {
                let item = item.trim().trim_matches('"').trim_matches('\'');
                if !item.is_empty() {
                    out.push(item.to_string());
                }
            }
        } else if value.is_empty() {
            index += 1;
            while index < lines.len() {
                let Some(item) = lines[index].trim().strip_prefix('-') else {
                    break;
                };
                let item = item.trim().trim_matches('"').trim_matches('\'');
                if !item.is_empty() {
                    out.push(item.to_string());
                }
                index += 1;
            }
            continue;
        }
        index += 1;
    }
    out
}

fn embedding_input(title: &str, chunk: &SourceChunk) -> String {
    let mut text = String::new();
    text.push_str(title);
    if !chunk.heading_path.is_empty() {
        text.push('\n');
        text.push_str(&chunk.heading_path);
    }
    text.push('\n');
    text.push_str(&chunk.content);
    trim_text(&text, MAX_EMBED_INPUT_CHARS)
}

pub(crate) async fn embed_texts(texts: &[String], cfg: &SearchEmbeddingConfig) -> Result<Vec<Vec<f32>>, String> {
    let mut out = Vec::with_capacity(texts.len());
    if supports_embedding_batch(cfg) {
        for batch in texts.chunks(EMBED_BATCH_SIZE) {
            let mut attempt = 0;
            loop {
                match fetch_embedding_batch(batch, cfg).await {
                    Ok(vectors) => {
                        out.extend(vectors);
                        break;
                    }
                    Err(err) if attempt < 2 => {
                        attempt += 1;
                        eprintln!("[SourceIndex] embedding batch failed (retry {attempt}): {err}");
                        tokio::time::sleep(Duration::from_millis(800 * attempt as u64)).await;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    } else {
        for text in texts {
            out.push(fetch_embedding_with_retry(text, cfg, 3).await?);
        }
    }
    Ok(out)
}

// ── Indexing ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IndexOutcome {
    pub source_path: String,
    /// `indexed`, `unchanged`, `empty`, or `unsupported`.
    pub status: String,
    pub chunks: usize,
    /// Document revision after this run (1 = first import).
    #[serde(default)]
    pub revision: i32,
    /// Passages new in this revision (embedded now).
    #[serde(default)]
    pub added: usize,
    /// Passages moved to history by this revision.
    #[serde(default)]
    pub retired: usize,
    /// Passages carried over unchanged (embeddings reused).
    #[serde(default)]
    pub kept: usize,
}

impl IndexOutcome {
    fn simple(source_path: String, status: &str, chunks: usize) -> Self {
        Self { source_path, status: status.to_string(), chunks, revision: 0, added: 0, retired: 0, kept: 0 }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectIndexSummary {
    pub indexed: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub removed: usize,
    pub chunks: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexStatus {
    pub enabled: bool,
    pub connected: bool,
    pub documents: i64,
    pub chunks: i64,
    pub models: Vec<String>,
    pub unindexed_sources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub(crate) fn source_rel_for(project_path: &str, source_path: &str) -> Result<String, String> {
    let normalized = source_path.replace('\\', "/");
    let project = project_key(project_path);
    let rel = normalized
        .strip_prefix(&format!("{project}/"))
        .unwrap_or(&normalized);
    let rel = normalize_rel_path(rel);
    if !rel.to_lowercase().starts_with("raw/sources/") || !is_public_read_rel(&rel) || is_hidden_rel(&rel) {
        return Err(format!("{rel} is not a file under raw/sources/"));
    }
    Ok(rel)
}

pub(crate) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Index (or re-index) one source file. `source_path` may be absolute or
/// project-relative. Unchanged content with the same embedding model is
/// skipped unless `force` is set.
pub async fn index_source(
    project_path: &str,
    source_path: &str,
    embedding: &SearchEmbeddingConfig,
    force: bool,
) -> Result<IndexOutcome, String> {
    if !embedding_usable(embedding) {
        return Err("Configure an embedding model (Settings → Embeddings) to index sources".to_string());
    }
    let cfg = active_config().ok_or_else(|| "Source index is not enabled".to_string())?;
    let url = cfg.url().unwrap_or_default().to_string();
    let rel = source_rel_for(project_path, source_path)?;
    let abs = safe_project_join(project_path, &rel)?;
    let key = project_key(project_path);
    let client = connect(&url).await?;

    let text = {
        let abs = abs.clone();
        tokio::task::spawn_blocking(move || read_source_text(&abs))
            .await
            .map_err(|err| format!("source read worker failed: {err}"))?
    };
    let Some(text) = text else {
        return Ok(IndexOutcome::simple(rel, "unsupported", 0));
    };
    let hash = sha256_hex(&text);
    let model = embedding.model.trim().to_string();

    if !force {
        let existing = client
            .query_opt(
                "SELECT content_hash, embedding_model, chunk_count, chunker_version FROM llmwiki_source_documents \
                 WHERE project_key = $1 AND source_path = $2",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("source index lookup failed: {err}"))?;
        if let Some(row) = existing {
            let (old_hash, old_model, count): (String, String, i32) = (row.get(0), row.get(1), row.get(2));
            if old_hash == hash && old_model == model && row.get::<_, i32>(3) == CHUNKER_VERSION {
                return Ok(IndexOutcome::simple(rel, "unchanged", count as usize));
            }
        }
    }

    let chunks = chunk_source_text(&text);
    if chunks.is_empty() {
        remove_source(project_path, &rel).await?;
        return Ok(IndexOutcome::simple(rel, "empty", 0));
    }
    let title = Path::new(&rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&rel)
        .to_string();

    // SCD2 merge: match new passages to current rows by content hash.
    let prior = client
        .query_opt(
            "SELECT embedding_model, revision, chunker_version, content_hash FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("source index lookup failed: {err}"))?;
    let (prior_model, prior_revision, prior_chunker, prior_hash): (Option<String>, i32, i32, String) = prior
        .map(|row| (Some(row.get(0)), row.get(1), row.get(2), row.get(3)))
        .unwrap_or((None, 0, CHUNKER_VERSION, String::new()));
    // Same extracted text: only the split changed, whatever the passages look like.
    let same_text = prior_hash == hash;
    // The chunking pipeline changed since this document was indexed: passages
    // whose text is still in the document were only re-split, not edited.
    let rechunk = prior_revision > 0 && prior_chunker != CHUNKER_VERSION;
    // A different embedding model re-embeds everything; content is the same,
    // so this is not a new revision of the document.
    let reembed_all = force || prior_model.as_deref().is_some_and(|m| m != model);
    let current_rows = client
        .query(
            "SELECT id, content_hash, heading_path, content FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND source_path = $2 AND kind = 'text'",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("current passages lookup failed: {err}"))?;
    let mut available: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    for row in &current_rows {
        available.entry(row.get::<_, String>(1)).or_default().push((row.get(0), row.get(2)));
    }
    // Match by content: unmatched current rows are real content changes and
    // go to history; matched rows are kept, or re-embedded in place (no
    // history) when the embedding model changed or a re-index is forced.
    let mut keep: Vec<(i64, &SourceChunk)> = Vec::new();
    let mut fresh: Vec<&SourceChunk> = Vec::new();
    let mut replace_all_ids: Vec<i64> = Vec::new();
    let mut new_chunks: Vec<&SourceChunk> = Vec::new();
    for chunk in &chunks {
        let digest = md5_hex(&chunk.content.replace('\0', ""));
        match available.get_mut(&digest).and_then(|rows| rows.pop()) {
            Some((id, _)) if reembed_all => {
                replace_all_ids.push(id);
                fresh.push(chunk);
            }
            Some((id, _)) => keep.push((id, chunk)),
            None => {
                fresh.push(chunk);
                new_chunks.push(chunk);
            }
        }
    }
    let mut retired: Vec<(i64, String)> = available.into_values().flatten().collect();
    // Re-chunk: unmatched old passages whose words are still in the new
    // passages are replaced quietly (no history, no new revision), and new
    // passages made of old text do not count as added content.
    let mut resplit_ids: Vec<i64> = Vec::new();
    let mut resplit_old: Vec<(String, String)> = Vec::new();
    if rechunk {
        let content_of: HashMap<i64, (String, String)> = current_rows
            .iter()
            .map(|row| (row.get::<_, i64>(0), (row.get::<_, String>(1), row.get::<_, String>(3))))
            .collect();
        let new_pool: std::collections::HashSet<u64> =
            chunks.iter().flat_map(|chunk| super::chunk_clean::shingles(&chunk.content)).collect();
        let old_pool: std::collections::HashSet<u64> =
            content_of.values().flat_map(|(_, content)| super::chunk_clean::shingles(content)).collect();
        retired.retain(|(id, _)| {
            let Some((hash, content)) = content_of.get(id) else { return true };
            if same_text || super::chunk_clean::coverage(content, &new_pool) >= super::chunk_clean::RECHUNK_SAME_CONTENT {
                resplit_ids.push(*id);
                resplit_old.push((hash.clone(), content.clone()));
                false
            } else {
                true
            }
        });
        new_chunks.retain(|chunk| !same_text && super::chunk_clean::coverage(&chunk.content, &old_pool) < super::chunk_clean::RECHUNK_SAME_CONTENT);
    }
    replace_all_ids.extend(resplit_ids.iter().copied());
    let new_content = new_chunks.len();

    let inputs: Vec<String> = fresh.iter().map(|chunk| embedding_input(&title, chunk)).collect();
    let vectors = if inputs.is_empty() { Vec::new() } else { embed_texts(&inputs, embedding).await? };
    if vectors.len() != fresh.len() {
        return Err(format!("embedding returned {} vectors for {} chunks", vectors.len(), fresh.len()));
    }
    if vectors.iter().any(|v| v.is_empty() || v.iter().any(|x| !x.is_finite())) {
        return Err("embedding returned invalid vectors".to_string());
    }
    let dims: i32 = match vectors.first() {
        Some(v) => v.len() as i32,
        None => client
            .query_opt("SELECT dims FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = $2", &[&key, &rel])
            .await
            .map_err(|err| format!("dims lookup failed: {err}"))?
            .map(|row| row.get(0))
            .unwrap_or(0),
    };
    if vectors.iter().any(|v| v.len() as i32 != dims) {
        return Err("embedding returned inconsistent vector sizes".to_string());
    }

    let content_changed = new_content > 0 || !retired.is_empty();
    let revision = if prior_revision == 0 {
        1
    } else if content_changed {
        prior_revision + 1
    } else {
        prior_revision
    };
    let retired_ids: Vec<i64> = retired.iter().map(|(id, _)| *id).collect();
    let changes = change_summary(
        retired.iter().map(|(_, heading)| heading.as_str()),
        new_chunks.iter().map(|chunk| chunk.heading_path.as_str()),
        current_rows.iter().map(|row| row.get::<_, String>(2)).collect::<Vec<_>>().iter().map(String::as_str),
        chunks.iter().map(|chunk| chunk.heading_path.as_str()),
    );
    let effective_from = crate::commands::doc_versions::parse_header_detail(&text).1;

    let _guard = project_write_lock(&key).await;
    client
        .batch_execute("BEGIN")
        .await
        .map_err(|err| format!("source index transaction failed: {err}"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result: Result<(), String> = async {
        if !retired_ids.is_empty() {
            client
                .execute(
                    &format!(
                        "INSERT INTO llmwiki_source_chunks_history ({HISTORY_COLUMNS}, valid_to, retired_revision) \
                         SELECT {HISTORY_COLUMNS}, now(), $2 FROM llmwiki_source_chunks WHERE id = ANY($1)"
                    ),
                    &[&retired_ids, &revision],
                )
                .await
                .map_err(|err| format!("archive passages failed: {err}"))?;
            client
                .execute("DELETE FROM llmwiki_source_chunks WHERE id = ANY($1)", &[&retired_ids])
                .await
                .map_err(|err| format!("retire passages failed: {err}"))?;
        }
        if !replace_all_ids.is_empty() {
            client
                .execute("DELETE FROM llmwiki_source_chunks WHERE id = ANY($1)", &[&replace_all_ids])
                .await
                .map_err(|err| format!("replace passages failed: {err}"))?;
        }
        // Kept passages may have moved; refresh position, heading and pages.
        for (id, chunk) in &keep {
            client
                .execute(
                    "UPDATE llmwiki_source_chunks SET chunk_index = $2, heading_path = $3, page_start = $4, page_end = $5 WHERE id = $1",
                    &[id, &(chunk.index as i32), &chunk.heading_path, &chunk.page_start, &chunk.page_end],
                )
                .await
                .map_err(|err| format!("update kept passage failed: {err}"))?;
        }
        for (batch_index, batch) in fresh.chunks(INSERT_BATCH_SIZE).enumerate() {
            let mut sql = String::from(
                "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, \
                 page_start, page_end, content, embedding_model, dims, embedding, revision) VALUES ",
            );
            let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
            for (row, chunk) in batch.iter().enumerate() {
                if row > 0 {
                    sql.push(',');
                }
                let base = params.len();
                sql.push_str(&format!(
                    "(${},${},${},${},${},${},${},${},${},${}::text::vector,${})",
                    base + 1, base + 2, base + 3, base + 4, base + 5,
                    base + 6, base + 7, base + 8, base + 9, base + 10, base + 11
                ));
                let vector = &vectors[batch_index * INSERT_BATCH_SIZE + row];
                params.push(Box::new(key.clone()));
                params.push(Box::new(rel.clone()));
                params.push(Box::new(chunk.index as i32));
                params.push(Box::new(chunk.heading_path.clone()));
                params.push(Box::new(chunk.page_start));
                params.push(Box::new(chunk.page_end));
                params.push(Box::new(chunk.content.replace('\0', "")));
                params.push(Box::new(model.clone()));
                params.push(Box::new(dims));
                params.push(Box::new(vector_literal(vector)));
                params.push(Box::new(revision));
            }
            let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
                params.iter().map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
            client
                .execute(sql.as_str(), &refs)
                .await
                .map_err(|err| format!("insert chunks failed: {err}"))?;
        }
        client
            .execute(
                "INSERT INTO llmwiki_source_documents (project_key, source_path, content_hash, embedding_model, dims, chunk_count, revision, indexed_at, chunker_version) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,now(),$8) \
                 ON CONFLICT (project_key, source_path) DO UPDATE SET content_hash = EXCLUDED.content_hash, \
                 embedding_model = EXCLUDED.embedding_model, dims = EXCLUDED.dims, chunk_count = EXCLUDED.chunk_count, \
                 revision = EXCLUDED.revision, indexed_at = now(), chunker_version = EXCLUDED.chunker_version",
                &[&key, &rel, &hash, &model, &dims, &(chunks.len() as i32), &revision, &CHUNKER_VERSION],
            )
            .await
            .map_err(|err| format!("record document failed: {err}"))?;
        if revision != prior_revision {
            client
                .execute(
                    "INSERT INTO llmwiki_source_revisions (project_key, source_path, revision, content_hash, effective_from, added, retired, kept, changes) \
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9::text::jsonb) ON CONFLICT (project_key, source_path, revision) DO NOTHING",
                    &[&key, &rel, &revision, &hash, &effective_from, &(new_content as i32), &(retired_ids.len() as i32), &((keep.len() + replace_all_ids.len()) as i32), &changes.to_string()],
                )
                .await
                .map_err(|err| format!("record revision failed: {err}"))?;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => {
            client
                .batch_execute("COMMIT")
                .await
                .map_err(|err| format!("source index commit failed: {err}"))?;
        }
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(err);
        }
    }
    drop(_guard);
    if dims > 0 {
        ensure_vector_index(&client, &url, dims).await?;
    }
    if !resplit_old.is_empty() {
        let current: Vec<(String, i32, String)> = chunks
            .iter()
            .map(|chunk| {
                let content = chunk.content.replace('\0', "");
                (md5_hex(&content), chunk.index as i32, content)
            })
            .collect();
        crate::commands::knowledge_graph::remap_resplit_evidence(&client, &key, &rel, &resplit_old, &current).await?;
    }
    Ok(IndexOutcome {
        source_path: rel,
        status: "indexed".to_string(),
        chunks: chunks.len(),
        revision,
        added: new_content,
        retired: retired_ids.len(),
        kept: keep.len() + replace_all_ids.len(),
    })
}

/// Non-generated chunk columns, for archiving rows into the history table.
const HISTORY_COLUMNS: &str = "id, project_key, source_path, chunk_index, heading_path, page_start, page_end, content, \
     embedding_model, dims, embedding, kind, media_path, revision, valid_from";

pub(crate) fn md5_hex(text: &str) -> String {
    use md5::{Digest, Md5};
    Md5::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Section-level summary of a revision: sections added, removed, and changed
/// (present before and after, with different passages).
pub(crate) fn change_summary<'a>(
    retired_headings: impl Iterator<Item = &'a str>,
    added_headings: impl Iterator<Item = &'a str>,
    before_headings: impl Iterator<Item = &'a str>,
    after_headings: impl Iterator<Item = &'a str>,
) -> serde_json::Value {
    let label = |h: &str| if h.is_empty() { "(untitled)".to_string() } else { h.to_string() };
    let before: BTreeSet<String> = before_headings.map(label).collect();
    let after: BTreeSet<String> = after_headings.map(label).collect();
    let touched: BTreeSet<String> = retired_headings.chain(added_headings).map(label).collect();
    let added: Vec<&String> = after.difference(&before).collect();
    let removed: Vec<&String> = before.difference(&after).collect();
    let changed: Vec<&String> = touched.iter().filter(|h| before.contains(*h) && after.contains(*h)).collect();
    serde_json::json!({ "addedSections": added, "removedSections": removed, "changedSections": changed })
}

pub async fn remove_source(project_path: &str, source_path: &str) -> Result<(), String> {
    remove_sources(project_path, &[source_path.to_string()]).await
}

/// `remove_source` for many sources in four statements.
pub async fn remove_sources(project_path: &str, source_paths: &[String]) -> Result<(), String> {
    if source_paths.is_empty() {
        return Ok(());
    }
    let rel = source_paths.iter().map(|p| source_rel_for(project_path, p)).collect::<Result<Vec<_>, _>>()?;
    let key = project_key(project_path);
    let client = active_client().await?;
    let _guard = project_write_lock(&key).await;
    client
        .execute(
            "DELETE FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = ANY($2)",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove chunks failed: {err}"))?;
    client
        .execute(
            "DELETE FROM llmwiki_source_chunks_history WHERE project_key = $1 AND source_path = ANY($2)",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove history failed: {err}"))?;
    client
        .execute(
            "DELETE FROM llmwiki_source_revisions WHERE project_key = $1 AND source_path = ANY($2)",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove revisions failed: {err}"))?;
    client
        .execute(
            "DELETE FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = ANY($2)",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove document failed: {err}"))?;
    Ok(())
}

/// A wiki page's index path (`wiki/concepts/x.md`) from an absolute or
/// project-relative path; `None` for anything outside `wiki/`.
fn wiki_rel_for(project_path: &str, page_path: &str) -> Option<String> {
    let normalized = page_path.replace('\\', "/");
    let project = project_key(project_path);
    let rel = normalized.strip_prefix(&format!("{project}/")).unwrap_or(&normalized);
    let rel = rel.trim_start_matches('/');
    let rel = if rel.starts_with("wiki/") { rel.to_string() } else if !rel.contains('/') || rel.split('/').count() == 2 { format!("wiki/{rel}") } else { return None };
    let rel = if rel.to_lowercase().ends_with(".md") { rel } else { format!("{rel}.md") };
    (!rel.split('/').any(|part| part == ".." || part.is_empty())).then_some(rel)
}

/// Remove deleted wiki pages from the search index (their passages, history,
/// revisions and document rows). Pages are indexed for search alongside the
/// sources; deleting a page must not leave its passages behind.
pub async fn remove_wiki_pages(project_path: &str, page_paths: &[String]) -> Result<usize, String> {
    let rels: Vec<String> = page_paths.iter().filter_map(|p| wiki_rel_for(project_path, p)).collect();
    if rels.is_empty() {
        return Ok(0);
    }
    let key = project_key(project_path);
    let client = active_client().await?;
    let _guard = project_write_lock(&key).await;
    for table in ["llmwiki_source_chunks", "llmwiki_source_chunks_history", "llmwiki_source_revisions"] {
        client
            .execute(format!("DELETE FROM {table} WHERE project_key = $1 AND source_path = ANY($2)").as_str(), &[&key, &rels])
            .await
            .map_err(|err| format!("remove wiki pages from {table} failed: {err}"))?;
    }
    let removed = client
        .execute(
            "DELETE FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = ANY($2) AND document_type = 'wiki'",
            &[&key, &rels],
        )
        .await
        .map_err(|err| format!("remove wiki page documents failed: {err}"))?;
    Ok(removed as usize)
}

fn list_source_files(project_path: &str) -> Vec<String> {
    let root = Path::new(project_path).join("raw").join("sources");
    if !root.is_dir() {
        return Vec::new();
    }
    WalkDir::new(&root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .take(MAX_INDEX_FILES)
        .map(|entry| relative_to_project(project_path, entry.path()))
        .filter(|rel| !is_hidden_rel(rel))
        .collect()
}

async fn indexed_documents(client: &Client, key: &str) -> Result<BTreeMap<String, (String, String)>, String> {
    let rows = client
        .query(
            "SELECT source_path, content_hash, embedding_model FROM llmwiki_source_documents WHERE project_key = $1",
            &[&key],
        )
        .await
        .map_err(|err| format!("list indexed documents failed: {err}"))?;
    Ok(rows
        .into_iter()
        .map(|row| (row.get::<_, String>(0), (row.get::<_, String>(1), row.get::<_, String>(2))))
        .collect())
}

fn list_wiki_files(project_path: &str) -> Vec<String> {
    let root = Path::new(project_path).join("wiki");
    if !root.is_dir() {
        return Vec::new();
    }
    WalkDir::new(&root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|ext| ext.to_str()) == Some("md")
        })
        .take(MAX_INDEX_FILES)
        .map(|entry| relative_to_project(project_path, entry.path()))
        .filter(|rel| rel.starts_with("wiki/") && !is_hidden_rel(rel))
        .collect()
}

async fn remove_wiki_document(client: &Client, key: &str, rel: &str) -> Result<(), String> {
    client
        .execute(
            "DELETE FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove wiki chunks failed: {err}"))?;
    client
        .execute(
            "DELETE FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove wiki document failed: {err}"))?;
    Ok(())
}

/// Index wiki markdown into the same chunk table as raw sources.
/// Unchanged pages are skipped. Deleted pages drop their rows.
pub async fn index_wiki_project(
    project_path: &str,
    embedding: &SearchEmbeddingConfig,
    force: bool,
) -> Result<ProjectIndexSummary, String> {
    if !embedding_usable(embedding) {
        return Err("Configure an embedding model (Settings → Embeddings) to index the wiki".to_string());
    }
    let cfg = active_config().ok_or_else(|| "Source index is not enabled".to_string())?;
    let url = cfg.url().unwrap_or_default().to_string();
    let client = connect(&url).await?;
    let key = project_key(project_path);
    let files = {
        let path = project_path.to_string();
        tokio::task::spawn_blocking(move || list_wiki_files(&path))
            .await
            .map_err(|err| format!("wiki listing failed: {err}"))?
    };
    let mut summary = ProjectIndexSummary::default();
    let existing: BTreeSet<String> = files.iter().cloned().collect();
    let indexed = client
        .query(
            "SELECT source_path FROM llmwiki_source_documents WHERE project_key = $1 AND document_type = 'wiki'",
            &[&key],
        )
        .await
        .map_err(|err| format!("list wiki documents failed: {err}"))?;
    for row in indexed {
        let rel: String = row.get(0);
        if !existing.contains(&rel) {
            remove_wiki_document(&client, &key, &rel).await?;
            summary.removed += 1;
        }
    }
    let model = embedding.model.trim().to_string();
    for rel in files {
        match index_one_wiki(&client, &url, &key, project_path, &rel, embedding, &model, force).await {
            Ok(outcome) => {
                match outcome.status.as_str() {
                    "indexed" => summary.indexed += 1,
                    "unchanged" => summary.unchanged += 1,
                    _ => summary.skipped += 1,
                }
                summary.chunks += outcome.chunks;
            }
            Err(err) => summary.errors.push(format!("{rel}: {err}")),
        }
    }
    Ok(summary)
}

async fn index_one_wiki(
    client: &Client,
    url: &str,
    key: &str,
    project_path: &str,
    rel: &str,
    embedding: &SearchEmbeddingConfig,
    model: &str,
    force: bool,
) -> Result<IndexOutcome, String> {
    let abs = safe_project_join(project_path, rel)?;
    let text = tokio::task::spawn_blocking(move || std::fs::read_to_string(abs).ok())
        .await
        .map_err(|err| format!("wiki read worker failed: {err}"))?
        .unwrap_or_default();
    if text.trim().is_empty() {
        remove_wiki_document(client, key, rel).await?;
        return Ok(IndexOutcome::simple(rel.to_string(), "empty", 0));
    }
    let hash = sha256_hex(&text);
    if !force {
        let existing = client
            .query_opt(
                "SELECT content_hash, embedding_model, chunk_count, chunker_version FROM llmwiki_source_documents \
                 WHERE project_key = $1 AND source_path = $2 AND document_type = 'wiki'",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("wiki index lookup failed: {err}"))?;
        if let Some(row) = existing {
            let (old_hash, old_model, count): (String, String, i32) = (row.get(0), row.get(1), row.get(2));
            if old_hash == hash && old_model == model && row.get::<_, i32>(3) == CHUNKER_VERSION {
                return Ok(IndexOutcome::simple(rel.to_string(), "unchanged", count as usize));
            }
        }
    }
    let chunks = chunk_source_text(&text);
    if chunks.is_empty() {
        remove_wiki_document(client, key, rel).await?;
        return Ok(IndexOutcome::simple(rel.to_string(), "empty", 0));
    }
    let file_name = Path::new(rel).file_name().and_then(|s| s.to_str()).unwrap_or(rel);
    let title = crate::commands::search::extract_title(&text, file_name);
    let provenance = frontmatter_sources(&text).join("\n");
    let inputs: Vec<String> = chunks.iter().map(|chunk| embedding_input(&title, chunk)).collect();
    let vectors = embed_texts(&inputs, embedding).await?;
    if vectors.len() != chunks.len() {
        return Err(format!("embedding returned {} vectors for {} wiki chunks", vectors.len(), chunks.len()));
    }
    let dims = vectors.first().map(|v| v.len() as i32).unwrap_or(0);
    let _guard = project_write_lock(&key).await;
    client.batch_execute("BEGIN").await.map_err(|err| format!("wiki index transaction failed: {err}"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result: Result<(), String> = async {
        client
            .execute(
                "DELETE FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("replace wiki chunks failed: {err}"))?;
        for (batch_index, batch) in chunks.chunks(INSERT_BATCH_SIZE).enumerate() {
            let mut sql = String::from(
                "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, \
                 page_start, page_end, content, embedding_model, dims, embedding, revision, document_type, title, provenance) VALUES ",
            );
            let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
            for (row, chunk) in batch.iter().enumerate() {
                if row > 0 {
                    sql.push(',');
                }
                let base = params.len();
                sql.push_str(&format!(
                    "(${},${},${},${},${},${},${},${},${},${}::text::vector,1,'wiki',${},${})",
                    base + 1, base + 2, base + 3, base + 4, base + 5,
                    base + 6, base + 7, base + 8, base + 9, base + 10, base + 11, base + 12
                ));
                let vector = &vectors[batch_index * INSERT_BATCH_SIZE + row];
                params.push(Box::new(key.to_string()));
                params.push(Box::new(rel.to_string()));
                params.push(Box::new(chunk.index as i32));
                params.push(Box::new(chunk.heading_path.clone()));
                params.push(Box::new(chunk.page_start));
                params.push(Box::new(chunk.page_end));
                params.push(Box::new(chunk.content.replace('\0', "")));
                params.push(Box::new(model.to_string()));
                params.push(Box::new(dims));
                params.push(Box::new(vector_literal(vector)));
                params.push(Box::new(title.clone()));
                params.push(Box::new(provenance.clone()));
            }
            let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
                params.iter().map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
            client.execute(sql.as_str(), &refs).await.map_err(|err| format!("insert wiki chunks failed: {err}"))?;
        }
        client
            .execute(
                "INSERT INTO llmwiki_source_documents (project_key, source_path, content_hash, embedding_model, dims, chunk_count, revision, indexed_at, document_type, chunker_version) \
                 VALUES ($1,$2,$3,$4,$5,$6,1,now(),'wiki',$7) \
                 ON CONFLICT (project_key, source_path) DO UPDATE SET content_hash = EXCLUDED.content_hash, \
                 embedding_model = EXCLUDED.embedding_model, dims = EXCLUDED.dims, chunk_count = EXCLUDED.chunk_count, \
                 document_type = 'wiki', indexed_at = now(), chunker_version = EXCLUDED.chunker_version",
                &[&key, &rel, &hash, &model, &dims, &(chunks.len() as i32), &CHUNKER_VERSION],
            )
            .await
            .map_err(|err| format!("record wiki document failed: {err}"))?;
        Ok(())
    }
    .await;
    match result {
        Ok(()) => client.batch_execute("COMMIT").await.map_err(|err| format!("wiki index commit failed: {err}"))?,
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            return Err(err);
        }
    }
    drop(_guard);
    if dims > 0 {
        ensure_vector_index(client, url, dims).await?;
    }
    Ok(IndexOutcome::simple(rel.to_string(), "indexed", chunks.len()))
}

fn store_path_cell() -> &'static OnceLock<std::path::PathBuf> {
    static PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
    &PATH
}

pub fn set_store_path(path: std::path::PathBuf) {
    let _ = store_path_cell().set(path);
}

/// Embedding settings saved by the app, for commands that run without one.
pub(crate) fn stored_embedding_config() -> Option<SearchEmbeddingConfig> {
    store_path_cell().get().and_then(|path| read_embedding_from_store(path))
}

fn read_embedding_from_store(path: &Path) -> Option<SearchEmbeddingConfig> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    serde_json::from_value(value.get("embeddingConfig")?.clone()).ok()
}

/// Re-index one wiki page after it is written. No-ops when Postgres or the
/// embedding model is not configured.
pub fn schedule_wiki_reindex(project_path: &str, rel: &str) {
    let Some(store) = store_path_cell().get() else {
        return;
    };
    let Some(embedding) = read_embedding_from_store(store) else {
        return;
    };
    if active_config().is_none() || !embedding_usable(&embedding) || !rel.starts_with("wiki/") {
        return;
    }
    let project_path = project_path.to_string();
    let rel = rel.to_string();
    tauri::async_runtime::spawn(async move {
        if let Err(err) = index_wiki_paths(&project_path, &[rel], &embedding).await {
            eprintln!("[SourceIndex] wiki reindex skipped: {err}");
        }
    });
}

pub async fn index_wiki_paths(
    project_path: &str,
    rels: &[String],
    embedding: &SearchEmbeddingConfig,
) -> Result<(), String> {
    if !embedding_usable(embedding) {
        return Err("Configure an embedding model (Settings → Embeddings) to index the wiki".to_string());
    }
    let cfg = active_config().ok_or_else(|| "Source index is not enabled".to_string())?;
    let url = cfg.url().unwrap_or_default().to_string();
    let client = connect(&url).await?;
    let key = project_key(project_path);
    let model = embedding.model.trim().to_string();
    for rel in rels {
        let rel = normalize_rel_path(rel);
        if !rel.starts_with("wiki/") || !rel.ends_with(".md") {
            continue;
        }
        index_one_wiki(&client, &url, &key, project_path, &rel, embedding, &model, false).await?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct WikiChunkHit {
    path: String,
    heading: String,
    title: String,
    content: String,
    score: f64,
    provenance: String,
}

/// Page score from the best chunk and one chunk under a different heading.
/// An exact title or filename is placed ahead of every other page.
pub(crate) fn rank_wiki_pages(query: &str, mut chunks: Vec<WikiChunkHit>, limit: usize) -> Vec<WikiChunkHit> {
    let needle = query.trim().to_lowercase();
    let mut by_page: BTreeMap<String, Vec<WikiChunkHit>> = BTreeMap::new();
    for chunk in chunks.drain(..) {
        by_page.entry(chunk.path.clone()).or_default().push(chunk);
    }
    let mut pages: Vec<WikiChunkHit> = Vec::new();
    for (_path, mut group) in by_page {
        group.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        let best = group[0].clone();
        let second = group.iter().find(|chunk| chunk.heading != best.heading);
        let mut page = best.clone();
        page.score = match second {
            Some(other) => 0.8 * best.score + 0.2 * other.score,
            None => best.score,
        };
        let stem = Path::new(&page.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .replace('-', " ")
            .to_lowercase();
        if !needle.is_empty() && (page.title.to_lowercase() == needle || stem == needle) {
            page.score += 1_000.0;
        }
        pages.push(page);
    }
    pages.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
    });
    pages.truncate(limit);
    pages
}

const WIKI_CANDIDATES: i64 = 30;
const GRAPH_BONUS: f64 = 0.25;

/// Wiki search against the shared Postgres index.
/// `Ok(None)` means the index is off, empty of wiki pages, or unreachable,
/// and the caller should use the filesystem scan.
pub async fn search_indexed_wiki(
    project_path: &str,
    query: &str,
    query_embedding: Option<Vec<f32>>,
    limit: usize,
    include_content: bool,
) -> Result<Option<crate::commands::search::ProjectSearchResponse>, String> {
    if active_config().is_none() {
        return Ok(None);
    }
    let client = match active_client().await {
        Ok(client) => client,
        Err(err) => {
            eprintln!("[SourceIndex] wiki index unavailable, using filesystem search: {err}");
            return Ok(None);
        }
    };
    let key = project_key(project_path);
    let wiki_docs: i64 = match client
        .query_one(
            "SELECT count(*) FROM llmwiki_source_documents WHERE project_key = $1 AND document_type = 'wiki'",
            &[&key],
        )
        .await
    {
        Ok(row) => row.get(0),
        Err(err) => {
            eprintln!("[SourceIndex] wiki index lookup failed, using filesystem search: {err}");
            return Ok(None);
        }
    };
    if wiki_docs == 0 {
        return Ok(None);
    }

    let mut fused: BTreeMap<(String, i32), (f64, String, String, String, String)> = BTreeMap::new();
    let mut vector_hits = 0usize;
    let mut token_hits = 0usize;
    if let Some(embedding) = query_embedding.filter(|v| !v.is_empty()) {
        let dims = embedding.len() as i32;
        let literal = vector_literal(&embedding);
        let (expr, cast) = vector_cast(dims);
        let sql = format!(
            "SELECT source_path, chunk_index, heading_path, title, left(content, 400), provenance FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND document_type = 'wiki' AND dims = $2 \
             ORDER BY {expr} <=> $3::text::{cast} LIMIT $4"
        );
        match client.query(sql.as_str(), &[&key, &dims, &literal, &WIKI_CANDIDATES]).await {
            Ok(rows) => {
                vector_hits = rows.len();
                for (rank, row) in rows.iter().enumerate() {
                    let entry = fused.entry((row.get(0), row.get(1))).or_insert_with(|| {
                        (0.0, row.get(2), row.get(3), row.get(4), row.get(5))
                    });
                    entry.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
                }
            }
            Err(err) => eprintln!("[SourceIndex] wiki vector search skipped: {err}"),
        }
    }
    // Words in most wiki passages are left out (see `selective_tsquery`).
    let wiki_tsquery = match selective_tsquery(&client, "llmwiki_source_chunks", "project_key = $1 AND document_type = 'wiki'", &key, &[], query, vector_hits == 0).await {
        Ok(q) => q,
        Err(err) => {
            eprintln!("[SourceIndex] wiki keyword terms skipped: {err}");
            build_tsquery(query)
        }
    };
    if let Some(tsquery) = wiki_tsquery {
        match client
            .query(
                "SELECT source_path, chunk_index, heading_path, title, left(content, 400), provenance \
                 FROM llmwiki_source_chunks, to_tsquery('simple', $2) q \
                 WHERE project_key = $1 AND document_type = 'wiki' AND tsv @@ q \
                 ORDER BY ts_rank_cd(tsv, q) DESC LIMIT $3",
                &[&key, &tsquery, &WIKI_CANDIDATES],
            )
            .await
        {
            Ok(rows) => {
                token_hits = rows.len();
                for (rank, row) in rows.iter().enumerate() {
                    let entry = fused.entry((row.get(0), row.get(1))).or_insert_with(|| {
                        (0.0, row.get(2), row.get(3), row.get(4), row.get(5))
                    });
                    entry.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
                }
            }
            Err(err) => eprintln!("[SourceIndex] wiki lexical search skipped: {err}"),
        }
    }
    let needle = query.trim().to_lowercase();
    if !needle.is_empty() {
        let like_file = format!("{needle}.md");
        if let Ok(rows) = client
            .query(
                "SELECT source_path, chunk_index, heading_path, title, left(content, 400), provenance FROM llmwiki_source_chunks \
                 WHERE project_key = $1 AND document_type = 'wiki' AND chunk_index = 0 \
                 AND (lower(title) = $2 OR lower(regexp_replace(source_path, '.*/', '')) = $3)",
                &[&key, &needle, &like_file],
            )
            .await
        {
            for row in rows {
                let entry = fused.entry((row.get(0), row.get(1))).or_insert_with(|| {
                    (0.0, row.get(2), row.get(3), row.get(4), row.get(5))
                });
                entry.0 += 3.0 / (RRF_K + 1.0);
            }
        }
    }
    if fused.is_empty() {
        return Ok(Some(crate::commands::search::ProjectSearchResponse {
            mode: "keyword".to_string(),
            results: Vec::new(),
            token_hits: 0,
            vector_hits: 0,
            graph_hits: 0,
            retrieval_mode: "postgres".to_string(),
        }));
    }
    let chunks: Vec<WikiChunkHit> = fused
        .into_iter()
        .map(|((path, _), (score, heading, title, content, provenance))| WikiChunkHit {
            path,
            heading,
            title,
            content,
            score,
            provenance,
        })
        .collect();
    let mut pages = rank_wiki_pages(query, chunks, limit.max(1));
    let graph_hits = boost_retrieved_neighbors(project_path, &mut pages);
    let results = pages
        .into_iter()
        .map(|page| {
            let content = include_content
                .then(|| std::fs::read_to_string(Path::new(project_path).join(&page.path)).unwrap_or_default());
            crate::commands::search::ProjectSearchResult {
                path: page.path,
                title: page.title,
                snippet: page.content.chars().take(240).collect(),
                title_match: page.score >= 1_000.0,
                score: page.score,
                vector_score: None,
                images: Vec::new(),
                content,
                graph_related_to: Vec::new(),
                source_paths: page
                    .provenance
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect(),
            }
        })
        .collect();
    let mode = if vector_hits > 0 && token_hits > 0 { "hybrid" } else if vector_hits > 0 { "vector" } else { "keyword" };
    Ok(Some(crate::commands::search::ProjectSearchResponse {
        mode: mode.to_string(),
        results,
        token_hits,
        vector_hits,
        graph_hits,
        retrieval_mode: "postgres".to_string(),
    }))
}

/// One-hop bonus among pages already in the result list. Neighbors that
/// were not retrieved are not inserted.
fn boost_retrieved_neighbors(project_path: &str, pages: &mut [WikiChunkHit]) -> usize {
    if pages.len() < 2 {
        return 0;
    }
    let mut links: Vec<(usize, usize)> = Vec::new();
    for (i, page) in pages.iter().take(10).enumerate() {
        let Ok(text) = std::fs::read_to_string(Path::new(project_path).join(&page.path)) else {
            continue;
        };
        let targets = crate::commands::search::extract_graph_links(&text);
        for target in targets {
            let alias = target.replace('\\', "/").trim_end_matches(".md").replace(' ', "-").to_lowercase();
            for (j, other) in pages.iter().enumerate() {
                if i == j {
                    continue;
                }
                let stem = Path::new(&other.path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if other.path.to_lowercase().ends_with(&alias) || stem == alias || other.title.eq_ignore_ascii_case(&target) {
                    links.push((i, j));
                }
            }
        }
    }
    let mut boosted = 0usize;
    for (seed, neighbor) in links {
        if pages[neighbor].score < 1_000.0 {
            pages[neighbor].score += GRAPH_BONUS / (RRF_K + seed as f64 + 1.0);
            boosted += 1;
        }
    }
    pages.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    boosted
}

/// Index every source in a project and remove rows for deleted files.
pub async fn index_project(
    project_path: &str,
    embedding: &SearchEmbeddingConfig,
    force: bool,
) -> Result<ProjectIndexSummary, String> {
    let client = active_client().await?;
    let key = project_key(project_path);
    let files = {
        let path = project_path.to_string();
        tokio::task::spawn_blocking(move || list_source_files(&path))
            .await
            .map_err(|err| format!("source listing failed: {err}"))?
    };
    let mut summary = ProjectIndexSummary::default();
    let existing: BTreeSet<String> = files.iter().cloned().collect();
    for rel in indexed_documents(&client, &key).await?.into_keys() {
        if rel.starts_with("wiki/") || existing.contains(&rel) {
            continue;
        }
        remove_source(project_path, &rel).await?;
        summary.removed += 1;
    }
    let wiki = index_wiki_project(project_path, embedding, force).await?;
    summary.indexed += wiki.indexed;
    summary.unchanged += wiki.unchanged;
    summary.skipped += wiki.skipped;
    summary.removed += wiki.removed;
    summary.chunks += wiki.chunks;
    summary.errors.extend(wiki.errors);
    for rel in files {
        match index_source(project_path, &rel, embedding, force).await {
            Ok(outcome) => {
                match outcome.status.as_str() {
                    "indexed" => summary.indexed += 1,
                    "unchanged" => summary.unchanged += 1,
                    _ => summary.skipped += 1,
                }
                summary.chunks += outcome.chunks;
            }
            Err(err) => summary.errors.push(format!("{rel}: {err}")),
        }
    }
    Ok(summary)
}

pub async fn index_status(project_path: &str, embedding_model: Option<&str>) -> IndexStatus {
    let mut status = IndexStatus {
        enabled: active_config().is_some(),
        ..IndexStatus::default()
    };
    if !status.enabled {
        return status;
    }
    let client = match active_client().await {
        Ok(client) => client,
        Err(err) => {
            status.error = Some(err);
            return status;
        }
    };
    status.connected = true;
    let key = project_key(project_path);
    let documents = match indexed_documents(&client, &key).await {
        Ok(documents) => documents,
        Err(err) => {
            status.error = Some(err);
            return status;
        }
    };
    status.documents = documents.len() as i64;
    status.models = documents
        .values()
        .map(|(_, model)| model.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if let Ok(row) = client
        .query_one("SELECT count(*) FROM llmwiki_source_chunks WHERE project_key = $1", &[&key])
        .await
    {
        status.chunks = row.get(0);
    }
    let files = list_source_files(project_path);
    status.unindexed_sources = files
        .into_iter()
        .filter(|rel| match documents.get(rel) {
            None => read_source_text_supported(rel),
            Some((_, model)) => embedding_model.is_some_and(|m| m.trim() != model),
        })
        .collect();
    status
}

fn read_source_text_supported(rel: &str) -> bool {
    let ext = Path::new(rel)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "md" | "markdown" | "org" | "txt" | "json" | "csv" | "tsv" | "yaml" | "yml" | "xml" | "html"
            | "pdf" | "doc" | "docx" | "docm" | "ppt" | "pps" | "pot" | "pptx" | "pptm" | "ppsx"
            | "ppsm" | "xls" | "xlsx" | "xlsm" | "xlsb" | "odt" | "ods" | "odp" | "rtf" | "epub" | "mobi"
    )
}

/// Connect, prepare the schema, and report pgvector's version.
pub async fn test_connection(url: &str) -> Result<String, String> {
    let client = connect(url.trim()).await?;
    let row = client
        .query_one("SELECT extversion FROM pg_extension WHERE extname = 'vector'", &[])
        .await
        .map_err(|err| format!("pgvector check failed: {err}"))?;
    let version: String = row.get(0);
    Ok(format!("Connected. pgvector {version}"))
}

// ── Search ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SourceSearchOptions {
    pub top_k: usize,
    pub max_chars: usize,
    pub prefer_paths: Vec<String>,
    /// Who is asking: graph facts private to a person (learned from their
    /// conversations) are shown only to them. Empty: shared facts only.
    pub viewer: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Hit {
    source_path: String,
    chunk_index: i32,
    score: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct Span {
    source_path: String,
    start: i32,
    end: i32,
    /// Chunk index of the best hit inside the span; its heading titles it.
    seed: i32,
    score: f64,
}

/// Build an OR full-text query from the question's content words. ASCII
/// words of four or more characters use prefix matching on their stem, so
/// "edicts" also matches "edict" and "ownership" matches "owner…".
pub(crate) fn build_tsquery(query: &str) -> Option<String> {
    let parts = tsquery_terms(query);
    (!parts.is_empty()).then(|| parts.join(" | "))
}

/// The OR-ed parts of [`build_tsquery`], each a valid tsquery on its own.
pub(crate) fn tsquery_terms(query: &str) -> Vec<String> {
    let mut parts = BTreeSet::new();
    for term in source_query_term_list(&query.to_lowercase()) {
        let clean: String = term.literal.chars().filter(|c| c.is_alphanumeric()).collect();
        if clean.is_empty() {
            continue;
        }
        if clean.is_ascii() && clean.len() >= 4 {
            let stem = stem_source_word(&clean);
            if stem.len() <= 4 {
                // Short stems match whole words only: "free" must not match
                // "freedom", but "freed" still matches through the word itself.
                parts.insert(stem.clone());
                parts.insert(clean);
            } else {
                parts.insert(format!("{}:*", &stem[..tsquery_prefix_len(stem.len())]));
            }
        } else {
            parts.insert(clean);
        }
    }
    parts.into_iter().collect()
}

/// A word matching more rows than this, in the rows being searched, is left
/// out of a keyword search: it says little about which rows fit (in memory,
/// "user" is in most of them), and an OR with it makes Postgres read and rank
/// most of the table on every search.
pub(crate) const KEYWORD_COMMON_ROWS: i64 = 2000;

/// How long a word's row count is reused: how common a word is changes slowly.
const KEYWORD_COUNT_TTL: Duration = Duration::from_secs(300);

/// Word row counts per (table, filter, parameters, word), kept by this
/// process. Counting a common word up to the cap reads that many rows, which
/// on every search cost more than the search itself.
fn keyword_counts() -> &'static std::sync::Mutex<HashMap<[u8; 32], (std::time::Instant, i64)>> {
    static COUNTS: OnceLock<std::sync::Mutex<HashMap<[u8; 32], (std::time::Instant, i64)>>> = OnceLock::new();
    COUNTS.get_or_init(Default::default)
}

/// [`build_tsquery`] without the words that match more than
/// [`KEYWORD_COMMON_ROWS`] rows of `table` under `filter` (counted with a
/// stop at the cap, through the full-text index, and remembered for a few
/// minutes). The filter's parameters are `key` ($1) then `params` ($2..).
/// When every word is that common, `None`, unless `keep_all` (there is no
/// other signal, as without embeddings): then the whole query, slow or not.
pub(crate) async fn selective_tsquery(
    client: &tokio_postgres::Client,
    table: &str,
    filter: &str,
    key: &str,
    params: &[String],
    query: &str,
    keep_all: bool,
) -> Result<Option<String>, tokio_postgres::Error> {
    let terms = tsquery_terms(query);
    if terms.is_empty() {
        return Ok(None);
    }
    let slot = |term: &str| -> [u8; 32] {
        let mut h = Sha256::new();
        for part in [table, filter, key].into_iter().chain(params.iter().map(String::as_str)).chain([term]) {
            h.update(part.as_bytes());
            h.update([0x1f]);
        }
        h.finalize().into()
    };
    let now = std::time::Instant::now();
    let mut counts: HashMap<String, i64> = HashMap::new();
    {
        let cache = keyword_counts().lock().unwrap_or_else(|e| e.into_inner());
        for term in &terms {
            if let Some((at, n)) = cache.get(&slot(term)) {
                if now.duration_since(*at) < KEYWORD_COUNT_TTL {
                    counts.insert(term.clone(), *n);
                }
            }
        }
    }
    let missing: Vec<String> = terms.iter().filter(|t| !counts.contains_key(*t)).cloned().collect();
    if !missing.is_empty() {
        let sql = format!(
            "SELECT t, (SELECT count(*) FROM (SELECT 1 FROM {table} WHERE {filter} AND tsv @@ to_tsquery('simple', t) LIMIT {}) x) \
             FROM unnest(${}::text[]) t",
            KEYWORD_COMMON_ROWS + 1,
            params.len() + 2
        );
        let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
        for p in params {
            refs.push(p);
        }
        refs.push(&missing);
        let rows = client.query(sql.as_str(), &refs).await?;
        let mut cache = keyword_counts().lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() > 200_000 {
            cache.retain(|_, (at, _)| now.duration_since(*at) < KEYWORD_COUNT_TTL);
            if cache.len() > 200_000 {
                cache.clear();
            }
        }
        for row in &rows {
            let (term, n): (String, i64) = (row.get(0), row.get(1));
            cache.insert(slot(&term), (now, n));
            counts.insert(term, n);
        }
    }
    let kept: Vec<&String> = terms.iter().filter(|t| counts.get(*t).is_some_and(|n| *n <= KEYWORD_COMMON_ROWS)).collect();
    Ok(match (kept.is_empty(), keep_all) {
        (false, _) => Some(kept.iter().map(|t| t.as_str()).collect::<Vec<_>>().join(" | ")),
        (true, true) => Some(terms.join(" | ")),
        (true, false) => None,
    })
}

/// Prefix length for full-text prefix matching: short words match exactly,
/// longer ones drop a few trailing characters so derived forms match
/// (ownership → owner:*, administration → administra:*).
fn tsquery_prefix_len(len: usize) -> usize {
    match len {
        0..=5 => len,
        6..=8 => len - 1,
        _ => (len - 4).max(5),
    }
}

/// Widen hits to neighbouring chunks and merge overlapping windows per file.
#[cfg(test)]
fn build_spans(hits: &[Hit], radius: i32, max_spans: usize) -> Vec<Span> {
    build_spans_with_exact(hits, radius, max_spans, &BTreeSet::new())
}

/// Like `build_spans`; hits from `exact_sources` are not widened, so their
/// version/section labels describe exactly one passage.
/// The chunks of a span `[start, end]` to show within `budget` characters:
/// the seed (best match) always, then the chunk after it (where a heading's
/// text continues), then the one before, and so on outward while they fit.
/// `len` gives a chunk's length, or `None` when it is missing.
fn seed_window(start: i32, end: i32, seed: i32, budget: usize, len: impl Fn(i32) -> Option<usize>) -> (i32, i32) {
    let seed = seed.clamp(start, end);
    let (mut first, mut last) = (seed, seed);
    let mut used = len(seed).unwrap_or(0);
    let (mut grow_after, mut grow_before) = (true, true);
    while grow_after || grow_before {
        if grow_after {
            match (last < end).then(|| len(last + 1)).flatten() {
                Some(n) if used + n <= budget => {
                    used += n;
                    last += 1;
                }
                _ => grow_after = false,
            }
        }
        if grow_before {
            match (first > start).then(|| len(first - 1)).flatten() {
                Some(n) if used + n <= budget => {
                    used += n;
                    first -= 1;
                }
                _ => grow_before = false,
            }
        }
    }
    (first, last)
}

fn build_spans_with_exact(hits: &[Hit], radius: i32, max_spans: usize, exact_sources: &BTreeSet<String>) -> Vec<Span> {
    let mut by_source: BTreeMap<&str, Vec<(i32, i32, i32, f64)>> = BTreeMap::new();
    for hit in hits {
        by_source
            .entry(hit.source_path.as_str())
            .or_default()
            .push(if hit.chunk_index >= crate::commands::source_images::IMAGE_CHUNK_BASE
                || exact_sources.contains(&hit.source_path)
            {
                // Figures stand alone: never widen them to neighbouring indexes.
                (hit.chunk_index, hit.chunk_index, hit.chunk_index, hit.score)
            } else {
                ((hit.chunk_index - radius).max(0), hit.chunk_index + radius, hit.chunk_index, hit.score)
            });
    }
    let mut spans = Vec::new();
    for (source, mut windows) in by_source {
        windows.sort_by_key(|w| w.0);
        // (start, end, seed, score)
        let mut current: Option<(i32, i32, i32, f64)> = None;
        for (start, end, seed, score) in windows {
            current = match current {
                Some((cs, ce, cseed, cscore)) if start <= ce + 1 => {
                    let (seed, score) = if score > cscore { (seed, score) } else { (cseed, cscore) };
                    Some((cs, ce.max(end), seed, score))
                }
                Some((cs, ce, cseed, cscore)) => {
                    spans.push(Span { source_path: source.to_string(), start: cs, end: ce, seed: cseed, score: cscore });
                    Some((start, end, seed, score))
                }
                None => Some((start, end, seed, score)),
            };
        }
        if let Some((cs, ce, cseed, cscore)) = current {
            spans.push(Span { source_path: source.to_string(), start: cs, end: ce, seed: cseed, score: cscore });
        }
    }
    spans.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    let mut spans = diversify_spans(spans, MAX_SPANS_PER_SOURCE_FIRST);
    spans.truncate(max_spans);
    spans
}

/// Reorder the top fused candidates with the reranker. Scores are rewritten
/// on the same scale (best keeps the top fused score), so later steps that
/// compare scores still work. On any error the fused order stays.
async fn rerank_hits(
    client: &Client,
    key: &str,
    query: &str,
    reranker: &super::rerank::RerankerConfig,
    hits: &mut Vec<Hit>,
) {
    let take = hits.len().min(super::rerank::RERANK_CANDIDATES);
    if take < 2 {
        return;
    }
    let paths: Vec<String> = hits[..take].iter().map(|h| h.source_path.clone()).collect();
    let indexes: Vec<i32> = hits[..take].iter().map(|h| h.chunk_index).collect();
    let rows = match client
        .query(
            "SELECT c.source_path, c.chunk_index, c.heading_path, c.content FROM llmwiki_source_chunks c \
             JOIN unnest($2::text[], $3::int[]) AS t(p, i) ON c.source_path = t.p AND c.chunk_index = t.i \
             WHERE c.project_key = $1",
            &[&key, &paths, &indexes],
        )
        .await
    {
        Ok(rows) => rows,
        Err(err) => {
            eprintln!("[SourceIndex] rerank skipped: {err}");
            return;
        }
    };
    let text: HashMap<(String, i32), String> = rows
        .iter()
        .map(|row| {
            let heading: String = row.get(2);
            let content: String = row.get(3);
            let doc = if heading.is_empty() { content } else { format!("{heading}\n{content}") };
            ((row.get::<_, String>(0), row.get::<_, i32>(1)), doc)
        })
        .collect();
    let documents: Vec<String> = hits[..take]
        .iter()
        .map(|h| text.get(&(h.source_path.clone(), h.chunk_index)).cloned().unwrap_or_default())
        .collect();
    match super::rerank::rerank(reranker, query, &documents).await {
        Ok(order) => {
            let top = hits[0].score;
            let head: Vec<Hit> = hits.drain(..take).collect();
            let mut reordered: Vec<Hit> = order
                .into_iter()
                .enumerate()
                .map(|(rank, i)| Hit { score: top * (1.0 - rank as f64 * 0.005), ..head[i].clone() })
                .collect();
            let floor = reordered.last().map(|h| h.score).unwrap_or(0.0);
            for rest in hits.iter_mut() {
                rest.score = rest.score.min(floor * 0.999);
            }
            reordered.append(hits);
            *hits = reordered;
        }
        Err(err) => eprintln!("[SourceIndex] rerank skipped: {err}"),
    }
}

/// Weight of the knowledge-graph leg in fusion, and whether it applies
/// only when the question names an entity the graph knows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GraphLeg {
    pub weight: f64,
    pub require_entities: bool,
}

/// Measured on evals/tutor-retrieval.json (20 questions, live Tutor index):
/// weight 1.0 → recall@1 0.65, MRR 0.767; 0.1 → 0.70, 0.812; 0 → 0.75,
/// 0.838. Vector and keyword search already find the passages graph facts
/// cite, so a full-weight graph leg mostly displaces better matches. A small
/// weight keeps it as a source of extra candidates for multi-hop questions.
pub(crate) const GRAPH_LEG: GraphLeg = GraphLeg { weight: 0.1, require_entities: false };

fn graph_leg_cell() -> &'static std::sync::Mutex<GraphLeg> {
    static CELL: OnceLock<std::sync::Mutex<GraphLeg>> = OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(GRAPH_LEG))
}

fn graph_leg() -> GraphLeg {
    graph_leg_cell().lock().map(|g| *g).unwrap_or(GRAPH_LEG)
}

#[cfg(test)]
pub(crate) fn set_graph_leg(leg: GraphLeg) {
    if let Ok(mut g) = graph_leg_cell().lock() {
        *g = leg;
    }
}

/// Passages matched by meaning for graph facts: at most this many, close in
/// absolute terms (cosine distance), and within `NEAR_MARGIN` of the closest
/// one, so a vague question does not pull facts from passages that are
/// merely the least unrelated. Measured on the Tutor project with
/// text-embedding-3-large: clear questions find passages at 0.40–0.55, an
/// unrelated one ("planning for tahoe january trip") nothing under 0.80.
const NEAR_MAX: usize = 8;
const NEAR_MAX_DISTANCE: f64 = 0.70;
const NEAR_MARGIN: f64 = 0.05;

/// Spans per document before other documents get a turn.
const MAX_SPANS_PER_SOURCE_FIRST: usize = 4;

/// Keep score order, but move a document's spans beyond the first `cap` after
/// every other document's top spans, so one long document cannot use up the
/// whole evidence budget. With a single document the order is unchanged.
fn diversify_spans(spans: Vec<Span>, cap: usize) -> Vec<Span> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let (mut first, mut later) = (Vec::with_capacity(spans.len()), std::collections::VecDeque::new());
    for span in spans {
        let count = counts.entry(span.source_path.clone()).or_default();
        *count += 1;
        if *count <= cap {
            first.push(span);
        } else {
            later.push_back(span);
        }
    }
    // A deferred span goes back in as soon as the next other-document span
    // is clearly weaker than it, so diversity never promotes weak matches.
    let mut out = Vec::with_capacity(first.len() + later.len());
    for span in first {
        while later.front().is_some_and(|deferred: &Span| span.score < deferred.score * DIVERSITY_MIN_RATIO) {
            out.push(later.pop_front().unwrap());
        }
        out.push(span);
    }
    out.extend(later);
    out
}

/// Another document's span must score at least this share of a deferred span.
const DIVERSITY_MIN_RATIO: f64 = 0.75;

pub(crate) fn page_label(start: Option<i32>, end: Option<i32>) -> Option<String> {
    match (start, end) {
        (Some(a), Some(b)) if a != b => Some(format!("pp. {}–{}", a.min(b), a.max(b))),
        (Some(a), _) | (None, Some(a)) => Some(format!("p. {a}")),
        _ => None,
    }
}

/// Top chunks of one document for the query (vector and keyword legs fused),
/// used to bring in the current version of a superseded document.
async fn restricted_hits(
    client: &Client,
    key: &str,
    source: &str,
    vector: Option<&(String, i32, String)>,
    tsquery: Option<&str>,
    limit: i64,
) -> Result<Vec<i32>, String> {
    let mut fused: BTreeMap<i32, f64> = BTreeMap::new();
    if let Some((model, dims, literal)) = vector {
        let (expr, cast) = vector_cast(*dims);
        let sql = format!(
            "SELECT chunk_index FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2 \
             AND document_type = 'source' AND embedding_model = $3 AND dims = $4 ORDER BY {expr} <=> $5::text::{cast} LIMIT $6"
        );
        let rows = client
            .query(sql.as_str(), &[&key, &source, model, dims, literal, &limit])
            .await
            .map_err(|err| format!("version vector search failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    if let Some(tsquery) = tsquery {
        let rows = client
            .query(
                "SELECT chunk_index FROM llmwiki_source_chunks, to_tsquery('simple', $3) q \
                 WHERE project_key = $1 AND source_path = $2 AND document_type = 'source' AND tsv @@ q ORDER BY ts_rank_cd(tsv, q) DESC LIMIT $4",
                &[&key, &source, &tsquery, &limit],
            )
            .await
            .map_err(|err| format!("version keyword search failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut ranked: Vec<(i32, f64)> = fused.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(ranked.into_iter().take(limit as usize).map(|(index, _)| index).collect())
}

/// Hybrid search over the project's indexed source chunks. Returns
/// `Ok(None)` when the index is not enabled or the project has no indexed
/// sources, so callers can fall back to keyword scanning.
pub async fn hybrid_search(
    project_path: &str,
    query: &str,
    embedding: Option<&SearchEmbeddingConfig>,
    options: &SourceSearchOptions,
) -> Result<Option<Vec<AgentReference>>, String> {
    if active_config().is_none() {
        return Ok(None);
    }
    let client = active_client().await?;
    let key = project_key(project_path);
    let source_docs: i64 = client
        .query_one(
            "SELECT count(*) FROM llmwiki_source_documents WHERE project_key = $1 AND document_type = 'source'",
            &[&key],
        )
        .await
        .map_err(|err| format!("source index lookup failed: {err}"))?
        .get(0);
    if source_docs == 0 {
        return Ok(None);
    }

    let candidate_limit: i64 = 60;
    // Vector leg: only when the configured model matches indexed rows.
    let mut vector: Option<(String, i32, String)> = None;
    if let Some(cfg) = embedding.filter(|cfg| embedding_usable(cfg)) {
        let model = cfg.model.trim().to_string();
        let dims_row = client
            .query_opt(
                "SELECT dims FROM llmwiki_source_documents WHERE project_key = $1 AND document_type = 'source' AND embedding_model = $2 LIMIT 1",
                &[&key, &model],
            )
            .await
            .map_err(|err| format!("source index lookup failed: {err}"))?;
        if let Some(row) = dims_row {
            let dims: i32 = row.get(0);
            if let Some(embedding) = resolve_query_embedding(query, None, Some(cfg.clone())).await? {
                if embedding.len() as i32 == dims {
                    vector = Some((model, dims, vector_literal(&embedding)));
                }
            }
        }
    }
    // Words in most source passages are left out (see `selective_tsquery`),
    // unless there is no vector leg to rank by meaning.
    let tsquery = match selective_tsquery(&client, "llmwiki_source_chunks", "project_key = $1 AND document_type = 'source'", &key, &[], query, vector.is_none()).await {
        Ok(q) => q,
        Err(err) => {
            eprintln!("[SourceIndex] keyword terms skipped: {err}");
            build_tsquery(query)
        }
    };
    if vector.is_none() && tsquery.is_none() {
        return Ok(None);
    }

    let mut fused: BTreeMap<(String, i32), f64> = BTreeMap::new();
    // Passages found by the question's text (vector or keyword), as opposed
    // to ones only the graph leg suggested.
    let mut text_found: BTreeSet<(String, i32)> = BTreeSet::new();
    // The passages closest to the question by meaning, best first; graph
    // facts extracted from them are matched semantically.
    let mut nearest: Vec<(String, i32)> = Vec::new();
    if let Some((model, dims, literal)) = vector.as_ref() {
        let (expr, cast) = vector_cast(*dims);
        let sql = format!(
            "SELECT source_path, chunk_index, ({expr} <=> $4::text::{cast})::float8 FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND document_type = 'source' AND embedding_model = $2 AND dims = $3 \
             ORDER BY {expr} <=> $4::text::{cast} LIMIT $5"
        );
        let rows = client
            .query(sql.as_str(), &[&key, model, dims, literal, &candidate_limit])
            .await
            .map_err(|err| format!("vector search failed: {err}"))?;
        let best = rows.first().map(|row| row.get::<_, f64>(2)).unwrap_or(0.0);
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry((row.get(0), row.get(1))).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            text_found.insert((row.get(0), row.get(1)));
            let distance: f64 = row.get(2);
            if rank < NEAR_MAX && distance <= NEAR_MAX_DISTANCE && distance <= best + NEAR_MARGIN {
                nearest.push((row.get(0), row.get(1)));
            }
        }
    }
    if let Some(tsquery) = tsquery.as_ref() {
        let rows = client
            .query(
                "SELECT source_path, chunk_index FROM llmwiki_source_chunks, to_tsquery('simple', $2) q \
                 WHERE project_key = $1 AND document_type = 'source' AND tsv @@ q ORDER BY ts_rank_cd(tsv, q) DESC LIMIT $3",
                &[&key, tsquery, &candidate_limit],
            )
            .await
            .map_err(|err| format!("keyword search failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry((row.get(0), row.get(1))).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            text_found.insert((row.get(0), row.get(1)));
        }
    }
    // Graph leg: chunks cited as evidence by facts about entities named in
    // the query (or matching its wording). Facts matched by meaning are only
    // shown, never ranked: their passages are the vector leg's own top hits.
    // Both lookups run together; a graph error never fails the search.
    let (leg_graph, shown_graph) = tokio::join!(
        crate::commands::knowledge_graph::graph_evidence(&client, &key, query, 15, &options.viewer),
        async {
            if nearest.is_empty() {
                Ok(None)
            } else {
                crate::commands::knowledge_graph::graph_evidence_near(&client, &key, query, 15, &nearest, &options.viewer).await
            }
        }
    );
    let graph = match leg_graph {
        Ok(graph) => graph,
        Err(err) => {
            eprintln!("[SourceIndex] knowledge graph leg skipped: {err}");
            None
        }
    };
    let shown_graph = match shown_graph {
        Ok(Some(shown)) => Some(shown),
        Ok(None) => graph.clone(),
        Err(err) => {
            eprintln!("[SourceIndex] semantic graph facts skipped: {err}");
            graph.clone()
        }
    };
    if let Some(graph) = graph.as_ref() {
        let leg = graph_leg();
        if !leg.require_entities || !graph.entities.is_empty() {
            for (rank, (source_path, chunk_index, _)) in graph.chunks.iter().take(candidate_limit as usize).enumerate() {
                *fused.entry((source_path.clone(), *chunk_index)).or_default() += leg.weight / (RRF_K + rank as f64 + 1.0);
            }
        }
    }
    if fused.is_empty() {
        // No passages: no evidence to show facts from.
        return Ok(Some(Vec::new()));
    }

    let preferred: BTreeSet<String> = options
        .prefer_paths
        .iter()
        .map(|p| normalize_rel_path(p).to_lowercase())
        .collect();
    let mut hits: Vec<Hit> = fused
        .into_iter()
        .map(|((source_path, chunk_index), score)| {
            let boost = if preferred.contains(&source_path.to_lowercase()) { PREFERRED_SOURCE_BOOST } else { 1.0 };
            Hit { source_path, chunk_index, score: score * boost }
        })
        .collect();
    // Ratings of earlier answers to questions close in meaning: passages
    // behind liked answers rise a little, those behind disliked ones sink.
    if let Some((model, dims, literal)) = vector.as_ref() {
        match crate::commands::feedback::passage_boosts(&client, &key, model, *dims, literal).await {
            Ok(boosts) if !boosts.is_empty() => {
                for hit in hits.iter_mut() {
                    if let Some(factor) = boosts.get(&(hit.source_path.clone(), hit.chunk_index)) {
                        hit.score *= factor;
                    }
                }
            }
            Ok(_) => {}
            Err(err) => eprintln!("[SourceIndex] feedback skipped: {err}"),
        }
    }
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    if let Some(reranker) = active_config().and_then(|c| c.reranker).filter(|r| r.usable()) {
        rerank_hits(&client, &key, query, &reranker, &mut hits).await;
    }

    let max_chars = options.max_chars.max(2_000);
    let seeds = (max_chars / 2_500).clamp(3, 40).max(options.top_k.min(10));
    hits.truncate(seeds);

    // Versions: when a superseded document is retrieved, always retrieve the
    // current version of the same document too, so the model can see what
    // changed and which value governs.
    let versions = crate::commands::doc_versions::project_versions(&client, &key)
        .await
        .unwrap_or_else(|err| {
            eprintln!("[SourceIndex] document versions skipped: {err}");
            Default::default()
        });
    let links = crate::commands::section_links::project_links(&client, &key, &versions)
        .await
        .unwrap_or_else(|err| {
            eprintln!("[SourceIndex] section links skipped: {err}");
            Vec::new()
        });
    let linked_older: BTreeSet<String> = links.iter().map(|l| l.older_source.clone()).collect();
    // Headings of retrieved passages from superseded documents.
    let mut hit_headings: HashMap<(String, i32), String> = HashMap::new();
    let superseded_sources: BTreeSet<String> = hits
        .iter()
        .filter(|h| versions.get(&h.source_path).is_some_and(|v| v.status == "superseded"))
        .map(|h| h.source_path.clone())
        .collect();
    for source in superseded_sources {
        let indexes: Vec<i32> = hits.iter().filter(|h| h.source_path == source).map(|h| h.chunk_index).collect();
        for row in client
            .query(
                "SELECT chunk_index, heading_path FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2 AND chunk_index = ANY($3)",
                &[&key, &source, &indexes],
            )
            .await
            .map_err(|err| format!("heading lookup failed: {err}"))?
        {
            hit_headings.insert((source.clone(), row.get(0)), row.get(1));
        }
    }
    let mut current_needed: BTreeMap<String, f64> = BTreeMap::new();
    let mut sections_needed: BTreeMap<(String, String), f64> = BTreeMap::new();
    for hit in &hits {
        let Some(by) = versions.get(&hit.source_path).and_then(|v| v.superseded_by.clone()) else {
            continue;
        };
        if linked_older.contains(&hit.source_path) {
            // Section-level: bring the section that replaces this one; a
            // section with no replacement is still in force.
            let heading = hit_headings.get(&(hit.source_path.clone(), hit.chunk_index)).cloned().unwrap_or_default();
            if let Some(link) = links.iter().find(|l| {
                l.older_source == hit.source_path && l.older_section == heading && l.relation == "replaces"
            }) {
                let entry = sections_needed.entry((link.newer_source.clone(), link.newer_section.clone())).or_insert(0.0);
                *entry = entry.max(hit.score);
            }
        } else if !hits.iter().any(|h| h.source_path == by) {
            let entry = current_needed.entry(by).or_insert(0.0);
            *entry = entry.max(hit.score);
        }
    }
    for ((source, section), score) in sections_needed {
        let rows = client
            .query(
                "SELECT chunk_index FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2 \
                 AND heading_path = $3 AND kind = 'text' ORDER BY chunk_index LIMIT 4",
                &[&key, &source, &section],
            )
            .await
            .map_err(|err| format!("replacing section lookup failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            let chunk_index: i32 = row.get(0);
            if !hits.iter().any(|h| h.source_path == source && h.chunk_index == chunk_index) {
                hits.push(Hit { source_path: source.clone(), chunk_index, score: score * (1.06 - rank as f64 * 0.02) });
            }
        }
    }
    for (current, score) in current_needed {
        let extra = restricted_hits(&client, &key, &current, vector.as_ref(), tsquery.as_deref(), 3).await?;
        for (rank, chunk_index) in extra.into_iter().enumerate() {
            hits.push(Hit { source_path: current.clone(), chunk_index, score: score * (1.05 - rank as f64 * 0.05) });
        }
    }
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    let radius = if max_chars >= 30_000 { 2 } else { 1 };
    // Room for the current-version passages added above.
    let exact: BTreeSet<String> = versions
        .iter()
        .filter(|(_, v)| v.status == "superseded")
        .map(|(path, _)| path.clone())
        .collect();
    let spans = build_spans_with_exact(&hits, radius, hits.len().max(seeds), &exact);
    // Show only graph facts whose evidence lies in the passages retrieved for
    // this answer, so loosely linked entities cannot pull in unrelated facts.
    // Only spans the question's own text found count: a span the graph leg
    // alone added would vouch for the very facts that suggested it.
    let covered: BTreeSet<(String, i32)> = spans
        .iter()
        .filter(|span| (span.start..=span.end).any(|i| text_found.contains(&(span.source_path.clone(), i))))
        .flat_map(|span| (span.start..=span.end).map(move |i| (span.source_path.clone(), i)))
        .collect();
    let fact_reference = shown_graph.map(|mut graph| {
        graph.facts.retain(|fact| {
            fact.evidence.iter().any(|e| covered.contains(&(e.source_path.clone(), e.chunk_index)))
        });
        let named: BTreeSet<String> =
            graph.facts.iter().flat_map(|f| [f.subject.clone(), f.object.clone()]).collect();
        graph.entities.retain(|name| named.contains(name));
        graph
    })
    .as_ref()
    .and_then(crate::commands::knowledge_graph::facts_reference);

    // Fetch chunk text for every span, one query per source.
    let mut needed: BTreeMap<String, Vec<i32>> = BTreeMap::new();
    for span in &spans {
        needed
            .entry(span.source_path.clone())
            .or_default()
            .extend(span.start..=span.end);
    }
    let mut texts: BTreeMap<(String, i32), (String, Option<i32>, Option<i32>, String)> = BTreeMap::new();
    let mut media_paths: BTreeMap<(String, i32), String> = BTreeMap::new();
    for (source, indexes) in needed {
        let rows = client
            .query(
                "SELECT chunk_index, heading_path, page_start, page_end, content, media_path FROM llmwiki_source_chunks \
                 WHERE project_key = $1 AND source_path = $2 AND chunk_index = ANY($3)",
                &[&key, &source, &indexes],
            )
            .await
            .map_err(|err| format!("chunk fetch failed: {err}"))?;
        for row in rows {
            let media: Option<String> = row.get(5);
            if let Some(media) = media {
                media_paths.insert((source.clone(), row.get(0)), media);
            }
            texts.insert(
                (source.clone(), row.get(0)),
                (row.get(1), row.get(2), row.get(3), row.get(4)),
            );
        }
    }

    let mut remaining = max_chars;
    let mut references = Vec::new();
    // "What changed?" questions get a dated summary of document updates and
    // revisions in the period they name, ahead of the passages.
    if crate::commands::changes::is_change_question(query) {
        match crate::commands::changes::change_reference(&client, &key, query, &versions, &links).await {
            Ok(Some(reference)) => {
                remaining = remaining.saturating_sub(reference.snippet.as_deref().map(|s| s.chars().count()).unwrap_or(0));
                references.push(reference);
            }
            Ok(None) => {}
            Err(err) => eprintln!("[SourceIndex] change summary skipped: {err}"),
        }
    }
    if let Some(reference) = fact_reference {
        remaining = remaining.saturating_sub(reference.snippet.as_deref().map(|s| s.chars().count()).unwrap_or(0));
        references.push(reference);
    }
    for span in spans {
        if remaining < 400 {
            break;
        }
        let mut body = String::new();
        let mut heading = String::new();
        let mut page_start = None;
        let mut page_end = None;
        // Keep the best-matching chunk whole and grow around it, so a long
        // span is never cut before the text that matched.
        let budget = MAX_SPAN_CHARS.min(remaining);
        let (first, last) = seed_window(span.start, span.end, span.seed, budget, |index| {
            texts.get(&(span.source_path.clone(), index)).map(|(_, _, _, content)| content.chars().count() + 2)
        });
        for index in first..=last {
            let Some((chunk_heading, start, end, content)) = texts.get(&(span.source_path.clone(), index)) else {
                continue;
            };
            if index == span.seed || heading.is_empty() {
                heading = chunk_heading.clone();
            }
            page_start = page_start.or(*start);
            page_end = end.or(page_end);
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(content);
        }
        if body.trim().is_empty() {
            continue;
        }
        let body = trim_text(body.trim(), budget);
        remaining = remaining.saturating_sub(body.chars().count());
        let file_name = Path::new(&span.source_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&span.source_path)
            .to_string();
        let file_label = file_name.clone();
        let mut title = file_name;
        if !heading.is_empty() {
            title.push_str(" — ");
            title.push_str(&trim_text(&heading, 120));
        }
        if let Some(pages) = page_label(page_start, page_end) {
            title.push_str(&format!(" ({pages})"));
        }
        let version_label = span_version_label(&versions, &links, &span.source_path, &heading);
        if let Some(label) = &version_label {
            title.push_str(&format!(" [{label}]"));
        }
        let body = match &version_label {
            Some(label) => format!("[Document version: {label}]\n{body}"),
            None => body,
        };
        if let Some(media) = media_paths.get(&(span.source_path.clone(), span.start)) {
            // Figure passage: link the image file; the snippet names the
            // source document and page for citation.
            let figure_title = match page_label(page_start, page_end) {
                Some(pages) => format!("Figure — {file_label} ({pages})"),
                None => format!("Figure — {file_label}"),
            };
            references.push(AgentReference {
                title: figure_title,
                path: media.clone(),
                kind: "image".to_string(),
                snippet: Some(format!("Source: {}\n{body}", span.source_path)),
                score: Some((span.score * 10_000.0).round() / 10_000.0),
                knowledge_context: None,
            });
            continue;
        }
        title.push_str(&format!(" #{first}"));
        references.push(AgentReference {
            title,
            path: span.source_path.clone(),
            kind: "source".to_string(),
            snippet: Some(body),
            score: Some((span.score * 10_000.0).round() / 10_000.0),
            knowledge_context: None,
        });
    }
    // As-of questions: a date earlier than a document's latest revision also
    // searches the passages that were in force then (history table).
    if let Some(as_of) = crate::commands::doc_versions::find_date(query) {
        match history_references(&client, &key, &as_of, vector.as_ref(), tsquery.as_deref()).await {
            Ok(mut history) => references.append(&mut history),
            Err(err) => eprintln!("[SourceIndex] history search skipped: {err}"),
        }
    }
    Ok(Some(references))
}

/// Version/section label for a passage: document version and date, plus
/// whether its section was replaced, confirmed, or is still in force.
fn span_version_label(
    versions: &HashMap<String, crate::commands::doc_versions::DocVersion>,
    links: &[crate::commands::section_links::SectionLink],
    source: &str,
    heading: &str,
) -> Option<String> {
    let doc = versions.get(source)?;
    let base = doc.label()?;
    let file = |path: &str| path.rsplit('/').next().unwrap_or(path).to_string();
    let section = |h: &str| if h.is_empty() { "header".to_string() } else { format!("§ {h}") };
    if doc.status == "superseded" {
        let newer = doc.superseded_by.clone().unwrap_or_default();
        let from = versions.get(&newer).and_then(|v| v.effective.clone());
        let has_links = links.iter().any(|l| l.older_source == source);
        if let Some(link) = links.iter().find(|l| l.older_source == source && l.older_section == heading) {
            let when = from.map(|d| format!(" from {d}")).unwrap_or_default();
            return Some(if link.relation == "confirms" {
                format!("{base}; this section is confirmed unchanged by {} {} — still in force", file(&newer), section(&link.newer_section))
            } else {
                format!("{base}; this section was replaced{when} by {} {}", file(&newer), section(&link.newer_section))
            });
        }
        if has_links {
            return Some(format!("{base}; this section is not changed by {} — still in force", file(&newer)));
        }
        return Some(base);
    }
    if let Some(link) = links.iter().find(|l| l.newer_source == source && l.newer_section == heading && l.relation == "replaces") {
        return Some(format!("{base}; replaces {} {}", file(&link.older_source), section(&link.older_section)));
    }
    Some(base)
}

/// Passages from earlier revisions of in-place-edited documents that were in
/// force on `as_of` (YYYY-MM-DD) but were later replaced.
async fn history_references(
    client: &Client,
    key: &str,
    as_of: &str,
    vector: Option<&(String, i32, String)>,
    tsquery: Option<&str>,
) -> Result<Vec<AgentReference>, String> {
    let rows = client
        .query(
            "SELECT source_path, revision, COALESCE(effective_from, to_char(created_at, 'YYYY-MM-DD')) \
             FROM llmwiki_source_revisions WHERE project_key = $1 ORDER BY source_path, revision",
            &[&key],
        )
        .await
        .map_err(|err| format!("revision lookup failed: {err}"))?;
    let mut by_source: BTreeMap<String, Vec<(i32, String)>> = BTreeMap::new();
    for row in rows {
        by_source.entry(row.get(0)).or_default().push((row.get(1), row.get(2)));
    }
    let mut references = Vec::new();
    for (source, revisions) in by_source {
        let Some(latest) = revisions.last().map(|(r, _)| *r) else {
            continue;
        };
        // Revision in force on the date: the last one effective on or before it.
        let active = revisions.iter().filter(|(_, eff)| eff.as_str() <= as_of).map(|(r, _)| *r).last();
        let Some(active) = active.filter(|r| *r < latest) else {
            continue;
        };
        let until = revisions.iter().find(|(r, _)| *r == active + 1).map(|(_, eff)| eff.clone()).unwrap_or_default();
        let mut fused: BTreeMap<i64, f64> = BTreeMap::new();
        if let Some(tsquery) = tsquery {
            for (rank, row) in client
                .query(
                    "SELECT id FROM llmwiki_source_chunks_history, to_tsquery('simple', $4) q WHERE project_key = $1 AND source_path = $2 \
                     AND revision <= $3 AND retired_revision > $3 AND tsv @@ q ORDER BY ts_rank_cd(tsv, q) DESC LIMIT 6",
                    &[&key, &source, &active, &tsquery],
                )
                .await
                .map_err(|err| format!("history keyword search failed: {err}"))?
                .iter()
                .enumerate()
            {
                *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            }
        }
        if let Some((model, dims, literal)) = vector {
            let (expr, cast) = vector_cast(*dims);
            let sql = format!(
                "SELECT id FROM llmwiki_source_chunks_history WHERE project_key = $1 AND source_path = $2 AND revision <= $3 \
                 AND retired_revision > $3 AND embedding_model = $4 AND dims = $5 ORDER BY {expr} <=> $6::text::{cast} LIMIT 6"
            );
            for (rank, row) in client
                .query(sql.as_str(), &[&key, &source, &active, model, dims, literal])
                .await
                .map_err(|err| format!("history vector search failed: {err}"))?
                .iter()
                .enumerate()
            {
                *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            }
        }
        let mut ranked: Vec<(i64, f64)> = fused.into_iter().collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let ids: Vec<i64> = ranked.iter().take(3).map(|(id, _)| *id).collect();
        if ids.is_empty() {
            continue;
        }
        let file = source.rsplit('/').next().unwrap_or(&source).to_string();
        for row in client
            .query(
                "SELECT id, heading_path, page_start, page_end, content FROM llmwiki_source_chunks_history WHERE id = ANY($1)",
                &[&ids],
            )
            .await
            .map_err(|err| format!("history fetch failed: {err}"))?
        {
            let heading: String = row.get(1);
            let label = format!(
                "revision {active}, in force until {}",
                if until.is_empty() { "a later revision".to_string() } else { until.clone() }
            );
            let mut title = if heading.is_empty() {
                format!("{file} (history)")
            } else {
                format!("{file} — {} (history)", trim_text(&heading, 100))
            };
            if let Some(pages) = page_label(row.get(2), row.get(3)) {
                title.push_str(&format!(" ({pages})"));
            }
            title.push_str(&format!(" [{label}] #h{}", row.get::<_, i64>(0)));
            references.push(AgentReference {
                title,
                path: source.clone(),
                kind: "source".to_string(),
                snippet: Some(format!(
                    "[Historical text — {label}; replaced by revision {}]\n{}",
                    active + 1,
                    trim_text(&row.get::<_, String>(4), MAX_SPAN_CHARS)
                )),
                score: None,
                knowledge_context: None,
            });
        }
    }
    Ok(references)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionInfo {
    pub source_path: String,
    pub revision: i32,
    pub effective_from: Option<String>,
    pub recorded_at: String,
    pub added: i32,
    pub retired: i32,
    pub kept: i32,
    pub changes: serde_json::Value,
    pub current: bool,
}

/// Revision history (SCD2 changelog) for one source or every source.
pub async fn source_history(project_path: &str, source_path: Option<&str>) -> Result<Vec<RevisionInfo>, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    let rel = match source_path {
        Some(path) => Some(source_rel_for(project_path, path)?),
        None => None,
    };
    let rows = client
        .query(
            "SELECT r.source_path, r.revision, r.effective_from, to_char(r.created_at, 'YYYY-MM-DD HH24:MI'), r.added, r.retired, r.kept, \
                    r.changes::text, r.revision = d.revision \
             FROM llmwiki_source_revisions r JOIN llmwiki_source_documents d ON d.project_key = r.project_key AND d.source_path = r.source_path \
             WHERE r.project_key = $1 AND ($2::text IS NULL OR r.source_path = $2) ORDER BY r.source_path, r.revision DESC",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("history lookup failed: {err}"))?;
    Ok(rows
        .into_iter()
        .map(|row| RevisionInfo {
            source_path: row.get(0),
            revision: row.get(1),
            effective_from: row.get(2),
            recorded_at: row.get(3),
            added: row.get(4),
            retired: row.get(5),
            kept: row.get(6),
            changes: serde_json::from_str(&row.get::<_, String>(7)).unwrap_or_default(),
            current: row.get(8),
        })
        .collect())
}

// ── Tauri commands ──────────────────────────────────────────────────────

use crate::panic_guard::run_guarded_async;

#[tauri::command]
pub async fn source_history_cmd(project_path: String, source_path: Option<String>) -> Result<Vec<RevisionInfo>, String> {
    run_guarded_async("source_history", async move { source_history(&project_path, source_path.as_deref()).await }).await
}

#[tauri::command]
pub async fn source_index_set_config(config: Option<SourceIndexConfig>) -> Result<(), String> {
    set_active_config(config);
    Ok(())
}

#[tauri::command]
pub async fn source_index_test(postgres_url: String) -> Result<String, String> {
    run_guarded_async("source_index_test", async move { test_connection(&postgres_url).await }).await
}

#[tauri::command]
pub async fn source_index_status(
    project_path: String,
    embedding_model: Option<String>,
) -> Result<IndexStatus, String> {
    run_guarded_async("source_index_status", async move {
        Ok(index_status(&project_path, embedding_model.as_deref()).await)
    })
    .await
}

#[tauri::command]
pub async fn source_index_document(
    project_path: String,
    source_path: String,
    cfg: SearchEmbeddingConfig,
    force: Option<bool>,
) -> Result<IndexOutcome, String> {
    run_guarded_async("source_index_document", async move {
        index_source(&project_path, &source_path, &cfg, force.unwrap_or(false)).await
    })
    .await
}

#[tauri::command]
pub async fn source_index_project(
    project_path: String,
    cfg: SearchEmbeddingConfig,
    force: Option<bool>,
) -> Result<ProjectIndexSummary, String> {
    run_guarded_async("source_index_project", async move {
        index_project(&project_path, &cfg, force.unwrap_or(false)).await
    })
    .await
}

#[tauri::command]
pub async fn source_index_wiki_pages(
    project_path: String,
    paths: Vec<String>,
    cfg: SearchEmbeddingConfig,
) -> Result<(), String> {
    run_guarded_async("source_index_wiki_pages", async move {
        if active_config().is_none() {
            return Ok(());
        }
        index_wiki_paths(&project_path, &paths, &cfg).await
    })
    .await
}

/// Remove deleted wiki pages from the search index. A no-op when the index
/// is disabled.
#[tauri::command]
pub async fn source_index_remove_wiki_pages(project_path: String, paths: Vec<String>) -> Result<usize, String> {
    run_guarded_async("source_index_remove_wiki_pages", async move {
        if active_config().is_none() {
            return Ok(0);
        }
        remove_wiki_pages(&project_path, &paths).await
    })
    .await
}

/// Remove a deleted source's chunks. A no-op when the index is disabled.
#[tauri::command]
pub async fn source_index_remove(project_path: String, source_path: String) -> Result<(), String> {
    run_guarded_async("source_index_remove", async move {
        if active_config().is_none() {
            return Ok(());
        }
        remove_source(&project_path, &source_path).await
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn wiki_page_index_paths() {
        let p = "/data/projects/acme";
        assert_eq!(wiki_rel_for(p, "/data/projects/acme/wiki/concepts/x.md").as_deref(), Some("wiki/concepts/x.md"));
        assert_eq!(wiki_rel_for(p, "wiki/entities/y.md").as_deref(), Some("wiki/entities/y.md"));
        assert_eq!(wiki_rel_for(p, "concepts/x").as_deref(), Some("wiki/concepts/x.md"), "a page id");
        assert_eq!(wiki_rel_for(p, "/data/projects/acme/raw/sources/a.pdf"), None, "not a wiki page");
        assert_eq!(wiki_rel_for(p, "wiki/../raw/x.md"), None);
    }

    #[test]
    fn pools_fit_each_instances_share_of_postgres() {
        let asked = PoolLimits { main: 32, lock: 16, side: 4 };
        // One server, max_connections 100: 100 - 3 - 10 = 87 >= 52, unchanged.
        assert_eq!(plan_pools(100, 3, 10, 1, asked), (asked, None));
        // Three servers share 87: 29 each.
        let (three, note) = plan_pools(100, 3, 10, 3, asked);
        assert!(note.is_some());
        assert_eq!(three.main + three.lock + three.side, 29, "{three:?}");
        assert!(three.lock >= 4 && three.side >= 2 && three.main >= 4);
        // A tiny database still leaves every pool usable.
        let (tiny, _) = plan_pools(20, 3, 10, 2, asked);
        assert!(tiny.main >= 4 && tiny.lock >= 1 && tiny.side >= 1, "{tiny:?}");
        // A big database never grows pools beyond what was asked.
        assert_eq!(plan_pools(1000, 3, 10, 2, asked).0, asked);
    }

    use super::*;

    #[test]
    fn seed_window_keeps_the_match_and_grows_after_it_first() {
        let len = |_: i32| Some(100);
        // Room for three: seed, the chunk after, the chunk before.
        assert_eq!(seed_window(10, 14, 12, 300, len), (11, 13));
        // Room for two: the chunk after wins (a heading's text follows it).
        assert_eq!(seed_window(10, 14, 12, 250, len), (12, 13));
        // A seed at the end of the span grows backwards.
        assert_eq!(seed_window(10, 14, 14, 300, len), (12, 14));
        // Too small even for the seed: the seed alone (trimmed later).
        assert_eq!(seed_window(10, 14, 12, 50, len), (12, 12));
        // Everything fits.
        assert_eq!(seed_window(10, 14, 12, 10_000, len), (10, 14));
        // A missing neighbour stops growth on that side only.
        let gap = |i: i32| if i == 13 { None } else { Some(100) };
        assert_eq!(seed_window(10, 14, 12, 10_000, gap), (10, 12));
    }

    #[test]
    fn chunker_tracks_headings_and_pages() {
        let mut text = String::from("# History of India\n\n## Page 47\n\n## Chapter 2: The Mauryas\n\n");
        for i in 0..12 {
            text.push_str(&format!("Paragraph {i} about Chandragupta and the administration of the empire, its provinces and officials.\n\n"));
        }
        text.push_str("## Page 48\n\n### Ashoka\n\n");
        for i in 0..14 {
            text.push_str(&format!("Ashoka paragraph {i}: the Kalinga war, Dhamma and the rock edicts that spread his message.\n\n"));
        }
        text.push_str("## Page 50\n\nClosing remarks on the Mauryan decline.\n");
        let chunks = chunk_source_text(&text);
        assert!(chunks.len() >= 2, "{chunks:#?}");
        assert!(chunks.iter().all(|c| c.content.chars().count() <= CHUNK_MAX_CHARS * 2));
        assert!(chunks.iter().all(|c| !c.content.contains("## Page")));
        let first = &chunks[0];
        assert_eq!(first.page_start, Some(47));
        assert!(first.heading_path.contains("The Mauryas"), "{}", first.heading_path);
        let ashoka = chunks.iter().find(|c| c.content.contains("Ashoka paragraph 0")).unwrap();
        assert!(ashoka.heading_path.ends_with("Ashoka"), "{}", ashoka.heading_path);
        assert!(ashoka.heading_path.contains("Chapter 2"));
        assert_eq!(ashoka.page_start, Some(48));
        let last = chunks.last().unwrap();
        assert_eq!(last.page_end, Some(50));
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.index, i);
        }
    }

    #[test]
    fn diversity_defers_only_against_comparable_spans() {
        let span = |source: &str, score: f64| Span { source_path: source.into(), start: 0, end: 0, seed: 0, score };
        let order = |spans: Vec<Span>| diversify_spans(spans, 2).into_iter().map(|s| format!("{}{}", s.source_path, s.score)).collect::<Vec<_>>();
        // B is comparable to A's third span: B goes first.
        assert_eq!(order(vec![span("A", 1.0), span("A", 0.9), span("A", 0.8), span("B", 0.7)]), ["A1", "A0.9", "B0.7", "A0.8"]);
        // B is much weaker: A's third span stays ahead of it.
        assert_eq!(order(vec![span("A", 1.0), span("A", 0.9), span("A", 0.8), span("B", 0.3)]), ["A1", "A0.9", "A0.8", "B0.3"]);
    }

    #[test]
    fn chunker_splits_text_without_structure() {
        let text = "word ".repeat(3_000);
        let chunks = chunk_source_text(&text);
        assert!(chunks.len() >= 6);
        assert!(chunks.iter().all(|c| c.heading_path.is_empty() && c.page_start.is_none()));
        assert!(chunks.iter().all(|c| c.content.chars().count() <= CHUNK_MAX_CHARS));
    }

    #[test]
    fn table_chunks_repeat_the_header_on_every_group() {
        let mut text = String::from("| SKU | Brand | Store |\n| --- | --- | --- |\n");
        for i in 0..40 {
            text.push_str(&format!("| P{i} | One8 | Delhi |\n"));
        }
        let parts = table_chunks(&text, 200).expect("table");
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|part| part.starts_with("| SKU | Brand | Store |")));
        assert!(parts.iter().all(|part| part.contains("| --- |")));
    }

    #[test]
    fn frontmatter_sources_reads_a_list() {
        let text = "---\ntitle: One8\nsources:\n  - raw/sources/inventory.md\n  - raw/sources/stores.md\n---\n# One8\n";
        assert_eq!(
            frontmatter_sources(text),
            vec!["raw/sources/inventory.md".to_string(), "raw/sources/stores.md".to_string()]
        );
    }

    #[test]
    fn exact_title_outranks_a_closer_vector_page() {
        let chunks = vec![
            WikiChunkHit {
                path: "wiki/inventory-optimization.md".into(),
                heading: "Overview".into(),
                title: "Inventory Optimization".into(),
                content: "semantic neighbor".into(),
                score: 0.9,
                provenance: String::new(),
            },
            WikiChunkHit {
                path: "wiki/inventory-reconciliation.md".into(),
                heading: "Procedure".into(),
                title: "Inventory Reconciliation".into(),
                content: "exact page".into(),
                score: 0.05,
                provenance: String::new(),
            },
            WikiChunkHit {
                path: "wiki/inventory-reconciliation.md".into(),
                heading: "Variance".into(),
                title: "Inventory Reconciliation".into(),
                content: "second section".into(),
                score: 0.04,
                provenance: String::new(),
            },
        ];
        let ranked = rank_wiki_pages("Inventory Reconciliation", chunks, 10);
        assert_eq!(ranked[0].path, "wiki/inventory-reconciliation.md");
        assert!(ranked[0].score > 1_000.0);
        assert!(ranked[0].score < 1_000.8);
    }

    #[test]
    fn tsquery_uses_prefix_stems_and_drops_stopwords() {
        let q = build_tsquery("What were the main features of Ashoka's Dhamma and edicts?").unwrap();
        assert!(q.contains("ashok:*"), "{q}");
        assert!(q.contains("dhamm:*"), "{q}");
        assert!(q.contains("edict:*"), "{q}");
        assert!(!q.contains("what") && !q.contains("the"), "{q}");
        assert!(build_tsquery("owner for growth intelligence platform").unwrap().contains("owner:*"));
        assert_eq!(build_tsquery("ownership").unwrap(), "owner:*");
        assert_eq!(build_tsquery("administration").unwrap(), "administra:*");
        assert!(build_tsquery("the of and").is_none());
        assert_eq!(build_tsquery("free").unwrap(), "free", "short words do not prefix-match");
        let cjk = build_tsquery("煤矿安全").unwrap();
        assert_eq!(cjk, "煤矿安全");
    }

    #[test]
    fn spans_merge_neighbouring_hits_per_file() {
        let hits = vec![
            Hit { source_path: "raw/sources/a.pdf".into(), chunk_index: 10, score: 0.05 },
            Hit { source_path: "raw/sources/a.pdf".into(), chunk_index: 12, score: 0.04 },
            Hit { source_path: "raw/sources/b.pdf".into(), chunk_index: 0, score: 0.03 },
            Hit { source_path: "raw/sources/a.pdf".into(), chunk_index: 30, score: 0.02 },
        ];
        let spans = build_spans(&hits, 1, 10);
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[0].start, spans[0].end, spans[0].seed, spans[0].score), (9, 13, 10, 0.05));
        assert_eq!(spans[1].source_path, "raw/sources/b.pdf");
        assert_eq!((spans[1].start, spans[1].end), (0, 1));
        assert_eq!((spans[2].start, spans[2].end), (29, 31));
        assert_eq!(build_spans(&hits, 1, 1).len(), 1);
    }

    #[test]
    fn helpers_format_vectors_pages_and_paths() {
        assert_eq!(vector_literal(&[0.5, -1.0, 2.25]), "[0.5,-1,2.25]");
        assert_eq!(page_label(Some(48), Some(50)), Some("pp. 48–50".to_string()));
        assert_eq!(page_label(Some(7), Some(7)), Some("p. 7".to_string()));
        assert_eq!(page_label(None, None), None);
        assert_eq!(vector_cast(1024).1, "vector(1024)");
        assert_eq!(vector_cast(3072).1, "halfvec(3072)");
        assert_eq!(
            source_rel_for("/p/proj", "/p/proj/raw/sources/a b.pdf").unwrap(),
            "raw/sources/a b.pdf"
        );
        assert_eq!(source_rel_for("/p/proj", "raw/sources/x.txt").unwrap(), "raw/sources/x.txt");
        assert!(source_rel_for("/p/proj", "wiki/x.md").is_err());
        assert!(source_rel_for("/p/proj", "raw/sources/.cache/x.txt").is_err());
        assert_eq!(page_marker("## Page 58"), Some(58));
        assert_eq!(page_marker("Page 3"), Some(3));
        assert_eq!(page_marker("## Pages of history"), None);
    }

    pub(crate) fn fake_embedding_config() -> SearchEmbeddingConfig {
        serde_json::from_value(serde_json::json!({
            "enabled": true,
            "endpoint": spawn_fake_embedding_server(),
            "apiKey": "",
            "model": "fake-bow-64",
        }))
        .unwrap()
    }

    pub(crate) fn policy_text(version: &str, effective: &str, threshold: &str, charge: &str) -> String {
        format!(
            "# Northstar Policy\n\nVersion: {version} | Effective: {effective}\n\n\
             ## Order Dispatch\n\nOrders placed before 2:00 PM IST on a business day are processed by the warehouse the same day. \
             Later orders are processed on the next business day. Processing does not guarantee courier pickup.\n\n\
             ## Shipping Charges\n\nStandard shipping is free for orders of {threshold} or more. Orders below the threshold \
             pay a standard shipping charge of {charge}. Express shipping is not offered by Northstar.\n"
        )
    }

    /// Editing a document in place keeps history (SCD2): unchanged passages
    /// are kept, replaced ones move to history, and a past date retrieves
    /// the text that was in force then.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn in_place_revision_keeps_history_and_answers_as_of() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let root = std::env::temp_dir().join(format!("llm-wiki-revision-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("raw/sources")).unwrap();
        let project = root.to_string_lossy().to_string();
        let file = root.join("raw/sources/policy.txt");
        std::fs::write(&file, policy_text("1.0", "1 November 2026", "Rs 1499", "Rs 99")).unwrap();
        let v1 = index_source(&project, "raw/sources/policy.txt", &embedding, false).await.unwrap();
        assert_eq!((v1.revision, v1.retired), (1, 0), "{v1:?}");
        std::fs::write(&file, policy_text("2.0", "1 December 2026", "Rs 1999", "Rs 129")).unwrap();
        let v2 = index_source(&project, "raw/sources/policy.txt", &embedding, false).await.unwrap();
        assert_eq!(v2.revision, 2, "{v2:?}");
        assert!(v2.kept >= 1, "unchanged Order Dispatch passage kept: {v2:?}");
        assert!(v2.retired >= 1 && v2.added >= 1, "{v2:?}");

        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let old_in_history: i64 = client
            .query_one(
                "SELECT count(*) FROM llmwiki_source_chunks_history WHERE project_key = $1 AND content LIKE '%Rs 1499%' AND retired_revision = 2",
                &[&key],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(old_in_history, 1);
        let old_current: i64 = client
            .query_one("SELECT count(*) FROM llmwiki_source_chunks WHERE project_key = $1 AND content LIKE '%Rs 1499%'", &[&key])
            .await
            .unwrap()
            .get(0);
        assert_eq!(old_current, 0);

        let history = source_history(&project, Some("raw/sources/policy.txt")).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(history[0].current && history[0].revision == 2);
        assert_eq!(history[0].effective_from.as_deref(), Some("2026-12-01"));
        let changed = history[0].changes["changedSections"].to_string();
        assert!(changed.contains("Shipping Charges"), "{changed}");
        assert!(!changed.contains("Order Dispatch"), "{changed}");

        let options = SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() };
        let past = hybrid_search(&project, "What was the shipping charge on November 20, 2026?", Some(&embedding), &options)
            .await
            .unwrap()
            .unwrap();
        let historical = past
            .iter()
            .find(|r| r.title.contains("(history)") && r.snippet.as_deref().unwrap_or("").contains("Rs 1499"))
            .expect("old shipping text from history for a past date");
        assert!(historical.title.contains("revision 1, in force until 2026-12-01"), "{}", historical.title);
        assert!(past.iter().any(|r| r.snippet.as_deref().unwrap_or("").contains("Rs 1999")));
        let now = hybrid_search(&project, "What is the shipping charge?", Some(&embedding), &options).await.unwrap().unwrap();
        assert!(now.iter().all(|r| !r.title.contains("(history)")));

        remove_source(&project, "raw/sources/policy.txt").await.unwrap();
        let left: i64 = client
            .query_one("SELECT count(*) FROM llmwiki_source_chunks_history WHERE project_key = $1", &[&key])
            .await
            .unwrap()
            .get(0);
        assert_eq!(left, 0, "deleting a source erases its history too");
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }

    /// An update with an unrelated file name that says it supersedes the
    /// knowledge base: linked by that statement, with section-level labels.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn partial_update_links_sections_by_content() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let root = std::env::temp_dir().join(format!("llm-wiki-partial-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("raw/sources")).unwrap();
        let project = root.to_string_lossy().to_string();
        std::fs::write(
            root.join("raw/sources/ops-kb.txt"),
            "# Northstar Operations Knowledge Base\n\nVersion: 1.0 | Published: 10 November 2026\n\n\
             ## Warranty and Repair\n\nFootwear carries a six month warranty against manufacturing defects. Tents and packs carry a two year warranty. \
             Repairs are booked through the service desk with the original invoice and serial number.\n\n\
             ## Shipping Charges\n\nStandard shipping is free for orders of Rs 1499 or more. Orders below the threshold pay a standard \
             shipping charge of Rs 99. Express shipping is not offered.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("raw/sources/december-changes.txt"),
            "# December changes\n\nVersion: 2.0 | Effective: 1 December 2026\n\n\
             This update supersedes specific facts in the Northstar Operations Knowledge Base (Version 1.0).\n\n\
             ## Updated Shipping Charges\n\nFrom 1 December standard shipping is free for orders of Rs 1999 or more. Orders below the threshold \
             pay a standard shipping charge of Rs 129. Express shipping is still not offered.\n",
        )
        .unwrap();
        index_source(&project, "raw/sources/ops-kb.txt", &embedding, false).await.unwrap();
        index_source(&project, "raw/sources/december-changes.txt", &embedding, false).await.unwrap();
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let versions = crate::commands::doc_versions::project_versions(&client, &key).await.unwrap();
        assert_eq!(versions["raw/sources/december-changes.txt"].status, "current");
        assert_eq!(versions["raw/sources/ops-kb.txt"].status, "superseded");
        let links = crate::commands::section_links::project_links(&client, &key, &versions).await.unwrap();
        assert!(
            links.iter().any(|l| l.older_section.ends_with("Shipping Charges") && l.newer_section.ends_with("Updated Shipping Charges") && l.relation == "replaces"),
            "{links:#?}"
        );
        let options = SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() };
        let refs = hybrid_search(&project, "Is standard shipping free, and what about the warranty for tents?", Some(&embedding), &options)
            .await
            .unwrap()
            .unwrap();
        let old_shipping = refs
            .iter()
            .find(|r| r.path.ends_with("ops-kb.txt") && r.snippet.as_deref().unwrap_or("").contains("Rs 1499"))
            .expect("baseline shipping passage");
        assert!(old_shipping.title.contains("replaced from 2026-12-01 by december-changes.txt"), "{}", old_shipping.title);
        assert!(refs.iter().any(|r| r.path.ends_with("december-changes.txt") && r.snippet.as_deref().unwrap_or("").contains("Rs 1999")));
        if let Some(warranty) = refs.iter().find(|r| r.title.contains("Warranty and Repair")) {
            assert!(warranty.title.contains("still in force"), "{}", warranty.title);
        }
        for source in ["raw/sources/ops-kb.txt", "raw/sources/december-changes.txt"] {
            remove_source(&project, source).await.unwrap();
        }
        client.execute("DELETE FROM llmwiki_section_links WHERE project_key = $1", &[&key]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }

    /// A baseline and an approved update: retrieving the baseline's passage
    /// also brings the update's, and both are labelled with their versions.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn superseded_versions_bring_in_the_current_document() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let client = active_client().await.unwrap();
        let key = format!("/tmp/llm-wiki-version-test-{}", uuid::Uuid::new_v4());
        let docs = [
            ("raw/sources/Northstar_Policy_Baseline.docx", vec![
                "Northstar Policy (Baseline) Version: 1.0 | Published: 10 November 2026",
                "Shipping. Standard shipping is free for orders of Rs 1499 or more. Orders below incur a charge of Rs 99.",
            ]),
            ("raw/sources/Northstar_Policy_Update.docx", vec![
                "Northstar Policy (Approved Update) Version: 2.0 | Effective: 1 December 2026. This update supersedes the Baseline.",
                "Effective 1 December 2026, the free delivery threshold rises to Rs 1999, replacing the previous threshold.",
            ]),
        ];
        for (path, chunks) in &docs {
            for (i, content) in chunks.iter().enumerate() {
                client
                    .execute(
                        "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, content, embedding_model, dims, embedding) \
                         VALUES ($1,$2,$3,$4,'test',3,'[1,0,0]'::text::vector)",
                        &[&key, path, &(i as i32), content],
                    )
                    .await
                    .unwrap();
            }
            client
                .execute(
                    "INSERT INTO llmwiki_source_documents (project_key, source_path, content_hash, embedding_model, dims, chunk_count) VALUES ($1,$2,$3,'test',3,2)",
                    &[&key, path, &format!("h-{path}")],
                )
                .await
                .unwrap();
        }
        // Wording matches only the baseline's shipping passage.
        let refs = hybrid_search(&key, "Is standard shipping free for an order?", None, &SourceSearchOptions { top_k: 3, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() })
            .await
            .unwrap()
            .unwrap();
        let baseline = refs.iter().find(|r| r.path.ends_with("Baseline.docx")).expect("baseline passage");
        let update = refs.iter().find(|r| r.path.ends_with("Update.docx")).expect("current version brought in");
        assert!(baseline.title.contains("superseded by Northstar_Policy_Update.docx"), "{}", baseline.title);
        assert!(update.title.contains("current version"), "{}", update.title);
        assert!(update.snippet.as_deref().unwrap().contains("Rs 1999"));
        assert!(update.snippet.as_deref().unwrap().starts_with("[Document version: v2.0, effective 2026-12-01, current version"));
        client.execute("DELETE FROM llmwiki_source_chunks WHERE project_key = $1", &[&key]).await.unwrap();
        client.execute("DELETE FROM llmwiki_source_documents WHERE project_key = $1", &[&key]).await.unwrap();
        set_active_config(None);
    }

    /// Deterministic bag-of-words embedding: texts sharing words get similar
    /// vectors, which is enough to exercise the vector leg end to end.
    pub(crate) fn fake_embedding(text: &str) -> Vec<f32> {
        let mut v = vec![0f32; 64];
        for word in text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 3) {
            let h = word.bytes().fold(7u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
            v[(h % 64) as usize] += 1.0;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.into_iter().map(|x| x / norm).collect()
    }

    pub(crate) fn spawn_fake_embedding_server() -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(request.as_reader(), &mut body);
                let value: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let inputs: Vec<String> = match &value["input"] {
                    serde_json::Value::Array(items) => items.iter().map(|i| i.as_str().unwrap_or("").to_string()).collect(),
                    other => vec![other.as_str().unwrap_or("").to_string()],
                };
                let data: Vec<serde_json::Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(i, text)| serde_json::json!({ "index": i, "embedding": fake_embedding(text) }))
                    .collect();
                let response = tiny_http::Response::from_string(serde_json::json!({ "data": data }).to_string())
                    .with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap());
                let _ = request.respond(response);
            }
        });
        format!("http://{addr}/v1/embeddings")
    }

    /// Full pipeline: read file → chunk → embed over HTTP → transactional
    /// insert → hybrid search with both legs → re-index skip → delete.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn index_source_and_hybrid_search_end_to_end() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding: SearchEmbeddingConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "endpoint": spawn_fake_embedding_server(),
            "apiKey": "",
            "model": "fake-bow-16",
        }))
        .unwrap();
        let root = std::env::temp_dir().join(format!("llm-wiki-index-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("raw/sources")).unwrap();
        let mut book = String::from("# History of India\n\n");
        for page in 1..=120 {
            book.push_str(&format!("## Page {page}\n\n"));
            if page == 47 {
                book.push_str("## Chapter 4: The Mauryan Empire\n\n### Ashoka and Dhamma\n\n");
                book.push_str("Ashoka renounced war after Kalinga. His Dhamma promoted tolerance, non-violence, respect for elders and welfare of all beings, proclaimed in rock edicts and pillar edicts across the empire.\n\n");
            } else {
                book.push_str(&format!("Page {page} discusses village agriculture, river trade, guild records and coinage in early kingdoms. Farmers paid revenue in grain and the markets grew along the river routes.\n\n"));
            }
        }
        std::fs::write(root.join("raw/sources/history.txt"), &book).unwrap();
        let project = root.to_string_lossy().to_string();

        let first = index_source(&project, "raw/sources/history.txt", &embedding, false).await.unwrap();
        assert_eq!(first.status, "indexed");
        assert!(first.chunks > 10, "{first:?}");
        let again = index_source(&project, &format!("{project}/raw/sources/history.txt"), &embedding, false)
            .await
            .unwrap();
        assert_eq!(again.status, "unchanged");

        let refs = hybrid_search(
            &project,
            "What did Ashoka's Dhamma teach?",
            Some(&embedding),
            &SourceSearchOptions { top_k: 5, max_chars: 12_000, prefer_paths: Vec::new(), viewer: String::new() },
        )
        .await
        .unwrap()
        .unwrap();
        let top = &refs[0];
        assert!(top.snippet.as_deref().unwrap().contains("Ashoka renounced war"), "{refs:#?}");
        assert!(top.title.contains("Ashoka and Dhamma"), "{}", top.title);
        assert!(top.title.contains("p. 4") || top.title.contains("pp. 4"), "{}", top.title);

        let status = index_status(&project, Some("fake-bow-16")).await;
        assert_eq!(status.documents, 1);
        assert!(status.unindexed_sources.is_empty());

        std::fs::remove_file(root.join("raw/sources/history.txt")).unwrap();
        let summary = index_project(&project, &embedding, false).await.unwrap();
        assert_eq!(summary.removed, 1);
        assert!(hybrid_search(&project, "Ashoka", Some(&embedding), &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() })
            .await
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }

    /// End-to-end against a real Postgres with pgvector, using synthetic
    /// embeddings (no embedding API). Run with:
    /// `LLM_WIKI_TEST_PG_URL=postgres://localhost/llm_wiki cargo test source_index -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn pgvector_hybrid_search_round_trip() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url.clone(), ..Default::default() }));
        let client = connect(&url).await.unwrap();
        let key = format!("/tmp/llm-wiki-test-{}", uuid::Uuid::new_v4());
        let model = "test-embedding";
        let dims: i32 = 8;
        let chunks = [
            ("Ashoka › Dhamma", Some(48), "Ashoka's Dhamma stressed tolerance and the edicts were inscribed on rocks.", [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("Ashoka › Dhamma", Some(49), "Rock Edict XIII describes Dhammavijaya after Kalinga.", [0.9, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
            ("Guptas", Some(80), "Chandragupta II and the golden age of the Guptas.", [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
        ];
        for (i, (heading, page, content, vector)) in chunks.iter().enumerate() {
            client
                .execute(
                    "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, page_start, page_end, content, embedding_model, dims, embedding) \
                     VALUES ($1,'raw/sources/history.pdf',$2,$3,$4,$4,$5,$6,$7,$8::text::vector)",
                    &[&key, &(i as i32), heading, page, content, &model, &dims, &vector_literal(vector)],
                )
                .await
                .unwrap();
        }
        client
            .execute(
                "INSERT INTO llmwiki_source_documents (project_key, source_path, content_hash, embedding_model, dims, chunk_count) VALUES ($1,'raw/sources/history.pdf','h',$2,$3,3)",
                &[&key, &model, &dims],
            )
            .await
            .unwrap();
        ensure_vector_index(&client, &url, dims).await.unwrap();

        // Keyword leg only (no embedding config): finds and expands the hit.
        let refs = hybrid_search(
            &key,
            "What did the edicts of Ashoka say?",
            None,
            &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() },
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!refs.is_empty());
        assert_eq!(refs[0].path, "raw/sources/history.pdf");
        assert!(refs[0].title.contains("Ashoka › Dhamma"), "{}", refs[0].title);
        assert!(refs[0].title.contains("pp. 48–49") || refs[0].title.contains("p. 48"), "{}", refs[0].title);
        assert!(refs[0].snippet.as_deref().unwrap().contains("Rock Edict XIII"));

        // Vector SQL path with the HNSW expression index.
        let (expr, cast) = vector_cast(dims);
        let rows = client
            .query(
                format!("SELECT chunk_index FROM llmwiki_source_chunks WHERE project_key = $1 AND embedding_model = $2 AND dims = $3 ORDER BY {expr} <=> $4::text::{cast} LIMIT $5").as_str(),
                &[&key, &model, &dims, &vector_literal(&[0.0, 0.0, 0.9, 0.1, 0.0, 0.0, 0.0, 0.0]), &2i64],
            )
            .await
            .unwrap();
        assert_eq!(rows[0].get::<_, i32>(0), 2);

        remove_source(&key, "raw/sources/history.pdf").await.unwrap();
        let left: i64 = client
            .query_one("SELECT count(*) FROM llmwiki_source_chunks WHERE project_key = $1", &[&key])
            .await
            .unwrap()
            .get(0);
        assert_eq!(left, 0);
        set_active_config(None);
    }

    /// A wiki summary page named after a source is not another version of it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn wiki_summary_is_not_a_version_of_its_source() {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let root = std::env::temp_dir().join(format!("llm-wiki-wikiversion-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("raw/sources")).unwrap();
        std::fs::create_dir_all(root.join("wiki/sources")).unwrap();
        let project = root.to_string_lossy().to_string();
        std::fs::write(root.join("raw/sources/msa.txt"), policy_text("1.0", "1 November 2026", "Rs 1499", "Rs 99")).unwrap();
        std::fs::write(root.join("wiki/sources/msa.md"), "---\ntype: source\n---\n# MSA summary\n\nVersion: 2.0. Effective 1 December 2026. Summary of the agreement and its shipping terms.\n").unwrap();
        index_source(&project, "raw/sources/msa.txt", &embedding, false).await.unwrap();
        index_wiki_paths(&project, &["wiki/sources/msa.md".to_string()], &embedding).await.unwrap();
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let wiki_docs: i64 = client
            .query_one("SELECT count(*) FROM llmwiki_source_documents WHERE project_key = $1 AND document_type = 'wiki'", &[&key])
            .await
            .unwrap()
            .get(0);
        assert_eq!(wiki_docs, 1);
        let versions = crate::commands::doc_versions::project_versions(&client, &key).await.unwrap();
        assert_eq!(versions.len(), 1, "{versions:?}");
        assert_eq!(versions["raw/sources/msa.txt"].status, "single");
        remove_source(&project, "raw/sources/msa.txt").await.unwrap();
        client.execute("DELETE FROM llmwiki_source_chunks WHERE project_key = $1", &[&key]).await.unwrap();
        client.execute("DELETE FROM llmwiki_source_documents WHERE project_key = $1", &[&key]).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }

    /// Compare graph-leg modes on an existing index (read-only):
    /// LLM_WIKI_TEST_PG_URL=… LLM_WIKI_EVAL_LIVE_PROJECT=/path LLM_WIKI_EVAL_CASES=… LLM_WIKI_EVAL_STORE=… \
    /// cargo test --lib graph_leg_modes_on_live_index -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn graph_leg_modes_on_live_index() {
        let (Ok(url), Ok(project), Ok(cases), Ok(store)) = (
            std::env::var("LLM_WIKI_TEST_PG_URL"),
            std::env::var("LLM_WIKI_EVAL_LIVE_PROJECT"),
            std::env::var("LLM_WIKI_EVAL_CASES"),
            std::env::var("LLM_WIKI_EVAL_STORE"),
        ) else {
            return;
        };
        let embedding = read_embedding_from_store(Path::new(&store)).expect("embedding config in store");
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let suite: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cases).unwrap()).unwrap();
        let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let options = SourceSearchOptions { top_k: 10, max_chars: 24_000, prefer_paths: Vec::new(), viewer: String::new() };
        let legs = [
            GraphLeg { weight: 1.0, require_entities: false },
            GraphLeg { weight: 0.0, require_entities: false },
            GraphLeg { weight: 0.1, require_entities: false },
            GraphLeg { weight: 0.2, require_entities: false },
            GraphLeg { weight: 0.3, require_entities: false },
            GraphLeg { weight: 1.0, require_entities: true },
            GraphLeg { weight: 0.3, require_entities: true },
        ];
        for mode in legs {
            set_graph_leg(mode);
            let mut ranks: Vec<Option<usize>> = Vec::new();
            let mut line = String::new();
            for case in suite["cases"].as_array().unwrap() {
                let q = case["q"].as_str().unwrap();
                let results = hybrid_search(&project, q, Some(&embedding), &options).await.unwrap().unwrap_or_default();
                let passages: Vec<_> = results.iter().filter(|r| !r.title.starts_with("Knowledge graph")).collect();
                let rank = passages.iter().position(|r| {
                    norm(&format!("{} {}", r.path, r.title)).contains(&norm(case["source"].as_str().unwrap()))
                        && norm(r.snippet.as_deref().unwrap_or("")).contains(&norm(case["text"].as_str().unwrap()))
                });
                line.push_str(&match rank { Some(0) => "✓ ".to_string(), Some(i) => format!("{} ", i + 1), None => "✗ ".to_string() });
                ranks.push(rank.map(|i| i + 1));
            }
            let n = ranks.len() as f64;
            let recall = |k: usize| ranks.iter().filter(|r| r.is_some_and(|r| r <= k)).count() as f64 / n;
            let mrr = ranks.iter().map(|r| r.map(|r| 1.0 / r as f64).unwrap_or(0.0)).sum::<f64>() / n;
            println!("w={} ent={}: @1 {:.2} @3 {:.2} @5 {:.2} @10 {:.2} MRR {:.3}   {line}", mode.weight, mode.require_entities, recall(1), recall(3), recall(5), recall(10), mrr);
        }
        set_graph_leg(GRAPH_LEG);
        set_active_config(None);
    }

    /// Retrieval evaluation on a copy of a real project, with the configured
    /// embedding model (costs embedding calls; never touches the live index):
    ///
    /// LLM_WIKI_TEST_PG_URL=… LLM_WIKI_EVAL_PROJECT=/path/to/project \
    /// LLM_WIKI_EVAL_CASES=../evals/tutor-retrieval.json \
    /// LLM_WIKI_EVAL_STORE=~/Library/Application\ Support/com.llmwiki.app/app-state.json \
    /// cargo test --lib retrieval_eval_on_project_copy -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn retrieval_eval_on_project_copy() {
        let (Ok(url), Ok(source), Ok(cases), Ok(store)) = (
            std::env::var("LLM_WIKI_TEST_PG_URL"),
            std::env::var("LLM_WIKI_EVAL_PROJECT"),
            std::env::var("LLM_WIKI_EVAL_CASES"),
            std::env::var("LLM_WIKI_EVAL_STORE"),
        ) else {
            return;
        };
        let embedding = read_embedding_from_store(Path::new(&store)).expect("embedding config in store");
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let root = std::env::temp_dir().join("llm-wiki-eval-copy");
        let project = root.to_string_lossy().to_string();
        if !root.join("raw/sources").exists() {
            std::fs::create_dir_all(root.join("raw")).unwrap();
            let status = std::process::Command::new("cp")
                .args(["-R", &format!("{source}/raw/sources"), &format!("{project}/raw/")])
                .status()
                .unwrap();
            assert!(status.success());
        }
        let summary = index_project(&project, &embedding, false).await.unwrap();
        println!("indexed copy: {summary:?}");
        let suite: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cases).unwrap()).unwrap();
        let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let options = SourceSearchOptions { top_k: 10, max_chars: 24_000, prefer_paths: Vec::new(), viewer: String::new() };
        let mut ranks: Vec<Option<usize>> = Vec::new();
        for case in suite["cases"].as_array().unwrap() {
            let q = case["q"].as_str().unwrap();
            let want_source = norm(case["source"].as_str().unwrap());
            let want_text = norm(case["text"].as_str().unwrap());
            let started = std::time::Instant::now();
            let results = hybrid_search(&project, q, Some(&embedding), &options).await.unwrap().unwrap_or_default();
            let passages: Vec<_> = results.iter().filter(|r| r.knowledge_context.is_none() && !r.title.starts_with("Knowledge graph")).collect();
            let rank = passages.iter().position(|r| {
                norm(&format!("{} {}", r.path, r.title)).contains(&want_source)
                    && norm(r.snippet.as_deref().unwrap_or("")).contains(&want_text)
            });
            let mark = match rank { Some(0) => "✓".to_string(), Some(i) => format!("@{}", i + 1), None => "✗".to_string() };
            println!("{mark:<4} {:>5}ms  {q}", started.elapsed().as_millis());
            if rank != Some(0) {
                println!("            top: {}", passages.first().map(|r| r.title.as_str()).unwrap_or("-"));
            }
            if rank.is_none() {
                for r in &passages {
                    println!("              · {} [{} chars]", r.title, r.snippet.as_deref().map(|s| s.len()).unwrap_or(0));
                }
            }
            ranks.push(rank.map(|i| i + 1));
        }
        let n = ranks.len() as f64;
        let recall = |k: usize| ranks.iter().filter(|r| r.is_some_and(|r| r <= k)).count() as f64 / n;
        let mrr = ranks.iter().map(|r| r.map(|r| 1.0 / r as f64).unwrap_or(0.0)).sum::<f64>() / n;
        println!("\nrecall@1 {:.2}  @3 {:.2}  @5 {:.2}  @10 {:.2}  MRR {:.3}", recall(1), recall(3), recall(5), recall(10), mrr);
        set_active_config(None);
    }

}

#[cfg(test)]
mod pool_tests {
    use super::*;

    fn configure() -> bool {
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return false;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        true
    }

    async fn pid(client: &Client) -> i32 {
        client.query_one("SELECT pg_backend_pid()", &[]).await.unwrap().get(0)
    }

    /// The old shared connection let one operation's rollback undo another
    /// operation's write. Each operation now has its own connection.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn transactions_are_private_to_their_operation() {
        if !configure() {
            return;
        }
        let setup = active_client().await.unwrap();
        setup.batch_execute("CREATE TABLE IF NOT EXISTS llmwiki_pool_probe (id text PRIMARY KEY)").await.unwrap();
        let tag = uuid::Uuid::new_v4().to_string();
        let (a, b) = (format!("{tag}-a"), format!("{tag}-b"));

        let first = active_client().await.unwrap();
        let second = active_client().await.unwrap();
        assert_ne!(pid(&first).await, pid(&second).await, "two operations, two connections");
        first.batch_execute("BEGIN").await.unwrap();
        first.execute("INSERT INTO llmwiki_pool_probe VALUES ($1)", &[&a]).await.unwrap();
        // Another request writes while the first is mid-transaction…
        second.execute("INSERT INTO llmwiki_pool_probe VALUES ($1)", &[&b]).await.unwrap();
        // …and the first rolls back: only its own write disappears.
        first.batch_execute("ROLLBACK").await.unwrap();
        let kept: Vec<String> = setup
            .query("SELECT id FROM llmwiki_pool_probe WHERE id LIKE $1 ORDER BY id", &[&format!("{tag}%")])
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(kept, vec![b.clone()]);
        setup.execute("DELETE FROM llmwiki_pool_probe WHERE id LIKE $1", &[&format!("{tag}%")]).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn projects_lock_apart_and_advisory_locks_span_connections() {
        if !configure() {
            return;
        }
        let key_a = format!("/tmp/lock-a-{}", uuid::Uuid::new_v4());
        let key_b = format!("/tmp/lock-b-{}", uuid::Uuid::new_v4());
        let held = write_lock_for(&key_a).lock_owned().await;
        let other = tokio::time::timeout(Duration::from_millis(200), write_lock_for(&key_b).lock_owned()).await;
        assert!(other.is_ok(), "another project is not blocked");
        let same = tokio::time::timeout(Duration::from_millis(200), write_lock_for(&key_a).lock_owned()).await;
        assert!(same.is_err(), "the same project waits");
        drop(held);

        // Across connections (and so across server instances), the advisory lock excludes.
        let one = active_client().await.unwrap();
        let two = active_client().await.unwrap();
        one.batch_execute("BEGIN").await.unwrap();
        project_xact_lock(&one, &key_a).await.unwrap();
        let free: bool = two.query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 7))", &[&key_a]).await.unwrap().get(0);
        assert!(!free, "held by the other connection's transaction");
        one.batch_execute("COMMIT").await.unwrap();
        let free: bool = two.query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 7))", &[&key_a]).await.unwrap().get(0);
        assert!(free, "released at commit");
        two.execute("SELECT pg_advisory_unlock(hashtextextended($1, 7))", &[&key_a]).await.unwrap();
    }

    /// The project write lock keeps out another server: one holding the
    /// project's lock in its own transaction makes a writer here wait; when it
    /// ends, the writer gets in; dropping the guard frees it for the others.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn project_write_lock_spans_servers() {
        if !configure() {
            return;
        }
        let key = format!("/tmp/write-lock-{}", uuid::Uuid::new_v4());
        // "Another server": a plain connection taking the same advisory lock.
        let other = active_client().await.unwrap();
        other.batch_execute("BEGIN").await.unwrap();
        other.execute("SELECT pg_advisory_xact_lock(hashtextextended($1, 11))", &[&key]).await.unwrap();
        let waiting = tokio::time::timeout(Duration::from_millis(300), project_write_lock(&key)).await;
        assert!(waiting.is_err(), "a writer here must wait for the other server");
        other.batch_execute("COMMIT").await.unwrap();
        let guard = tokio::time::timeout(Duration::from_secs(5), project_write_lock(&key)).await.expect("gets in once the other server is done");
        assert!(guard.shared(), "held in Postgres, not only in this process");
        let free: bool = other.query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 11))", &[&key]).await.unwrap().get(0);
        assert!(!free, "the other server is kept out while held");
        drop(guard);
        let mut freed = false;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            freed = other.query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 11))", &[&key]).await.unwrap().get(0);
            if freed {
                break;
            }
        }
        assert!(freed, "released after the guard is dropped");
        other.execute("SELECT pg_advisory_unlock(hashtextextended($1, 11))", &[&key]).await.unwrap();
        // A writer's own transaction lock (seed 7) does not collide with it.
        let guard = project_write_lock(&key).await;
        let client = active_client().await.unwrap();
        client.batch_execute("BEGIN").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), project_xact_lock(&client, &key)).await.expect("no self-deadlock").unwrap();
        client.batch_execute("COMMIT").await.unwrap();
        drop(guard);
    }

    /// An operation that returns early inside a transaction must not hand the
    /// next operation a connection that is still in it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn a_transaction_left_open_does_not_leak() {
        if !configure() {
            return;
        }
        let key = format!("/tmp/leak-{}", uuid::Uuid::new_v4());
        let leaked = active_client().await.unwrap();
        let leaked_pid = pid(&leaked).await;
        leaked.batch_execute("BEGIN").await.unwrap();
        leaked.batch_execute("SET LOCAL application_name = 'leaked'").await.unwrap();
        project_xact_lock(&leaked, &key).await.unwrap();
        drop(leaked);
        // Check out connections until the same backend comes back.
        let mut held = Vec::new();
        for _ in 0..pool_size() {
            let client = active_client().await.unwrap();
            if pid(&client).await == leaked_pid {
                let name: String = client.query_one("SELECT current_setting('application_name')", &[]).await.unwrap().get(0);
                assert_ne!(name, "leaked", "transaction settings are gone");
                let free: bool = client.query_one("SELECT pg_try_advisory_lock(hashtextextended($1, 7))", &[&key]).await.unwrap().get(0);
                assert!(free, "its locks were released: the transaction was rolled back");
                client.execute("SELECT pg_advisory_unlock(hashtextextended($1, 7))", &[&key]).await.unwrap();
                return;
            }
            held.push(client);
        }
        panic!("the leaked connection never came back to the pool");
    }
}
