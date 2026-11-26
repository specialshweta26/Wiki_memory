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

use std::collections::{BTreeMap, BTreeSet};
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
CREATE INDEX IF NOT EXISTS llmwiki_source_chunks_doc
    ON llmwiki_source_chunks (project_key, source_path, chunk_index);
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

struct CachedClient {
    url: String,
    client: Arc<Client>,
}

fn client_cell() -> &'static tokio::sync::Mutex<Option<CachedClient>> {
    static CLIENT: OnceLock<tokio::sync::Mutex<Option<CachedClient>>> = OnceLock::new();
    CLIENT.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// Writes use explicit BEGIN/COMMIT on the shared connection, so they are
/// serialised. Reads may run concurrently.
pub(crate) fn write_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn ensured_dims() -> &'static std::sync::Mutex<BTreeSet<(String, i32)>> {
    static DIMS: OnceLock<std::sync::Mutex<BTreeSet<(String, i32)>>> = OnceLock::new();
    DIMS.get_or_init(|| std::sync::Mutex::new(BTreeSet::new()))
}

async fn connect(url: &str) -> Result<Arc<Client>, String> {
    let mut cached = client_cell().lock().await;
    if let Some(existing) = cached.as_ref() {
        if existing.url == url && !existing.client.is_closed() {
            return Ok(existing.client.clone());
        }
    }
    let (client, connection) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_postgres::connect(url, NoTls))
        .await
        .map_err(|_| "Timed out connecting to Postgres".to_string())?
        .map_err(|err| format!("Could not connect to Postgres: {err}"))?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            eprintln!("[SourceIndex] Postgres connection closed: {err}");
        }
    });
    client
        .batch_execute(SCHEMA_SQL)
        .await
        .map_err(|err| format!("Could not prepare source index schema (is pgvector installed?): {err}"))?;
    // pgvector >= 0.8: keep returning rows when the project filter removes
    // HNSW candidates. Older versions ignore this setting.
    let _ = client.batch_execute("SET hnsw.iterative_scan = relaxed_order").await;
    let client = Arc::new(client);
    *cached = Some(CachedClient {
        url: url.to_string(),
        client: client.clone(),
    });
    Ok(client)
}

pub(crate) async fn active_client() -> Result<Arc<Client>, String> {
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
                if content.chars().count() > CHUNK_MAX_CHARS {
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
            if builder.has_body && builder.buf.trim().chars().count() >= CHUNK_MIN_SECTION_CHARS {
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
        return Ok(IndexOutcome { source_path: rel, status: "unsupported".to_string(), chunks: 0 });
    };
    let hash = sha256_hex(&text);
    let model = embedding.model.trim().to_string();

    if !force {
        let existing = client
            .query_opt(
                "SELECT content_hash, embedding_model, chunk_count FROM llmwiki_source_documents \
                 WHERE project_key = $1 AND source_path = $2",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("source index lookup failed: {err}"))?;
        if let Some(row) = existing {
            let (old_hash, old_model, count): (String, String, i32) = (row.get(0), row.get(1), row.get(2));
            if old_hash == hash && old_model == model {
                return Ok(IndexOutcome { source_path: rel, status: "unchanged".to_string(), chunks: count as usize });
            }
        }
    }

    let chunks = chunk_source_text(&text);
    if chunks.is_empty() {
        remove_source(project_path, &rel).await?;
        return Ok(IndexOutcome { source_path: rel, status: "empty".to_string(), chunks: 0 });
    }
    let title = Path::new(&rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&rel)
        .to_string();
    let inputs: Vec<String> = chunks.iter().map(|chunk| embedding_input(&title, chunk)).collect();
    let vectors = embed_texts(&inputs, embedding).await?;
    if vectors.len() != chunks.len() {
        return Err(format!("embedding returned {} vectors for {} chunks", vectors.len(), chunks.len()));
    }
    let dims = vectors[0].len();
    if dims == 0 || vectors.iter().any(|v| v.len() != dims || v.iter().any(|x| !x.is_finite())) {
        return Err("embedding returned inconsistent or invalid vectors".to_string());
    }
    let dims = dims as i32;

    let _guard = write_lock().lock().await;
    client
        .batch_execute("BEGIN")
        .await
        .map_err(|err| format!("source index transaction failed: {err}"))?;
    let result: Result<(), String> = async {
        client
            .execute(
                "DELETE FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2 AND kind = 'text'",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("delete old chunks failed: {err}"))?;
        for (batch_index, batch) in chunks.chunks(INSERT_BATCH_SIZE).enumerate() {
            let mut sql = String::from(
                "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, \
                 page_start, page_end, content, embedding_model, dims, embedding) VALUES ",
            );
            let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
            for (row, chunk) in batch.iter().enumerate() {
                if row > 0 {
                    sql.push(',');
                }
                let base = params.len();
                sql.push_str(&format!(
                    "(${},${},${},${},${},${},${},${},${},${}::text::vector)",
                    base + 1, base + 2, base + 3, base + 4, base + 5,
                    base + 6, base + 7, base + 8, base + 9, base + 10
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
                "INSERT INTO llmwiki_source_documents (project_key, source_path, content_hash, embedding_model, dims, chunk_count, indexed_at) \
                 VALUES ($1,$2,$3,$4,$5,$6,now()) \
                 ON CONFLICT (project_key, source_path) DO UPDATE SET content_hash = EXCLUDED.content_hash, \
                 embedding_model = EXCLUDED.embedding_model, dims = EXCLUDED.dims, chunk_count = EXCLUDED.chunk_count, indexed_at = now()",
                &[&key, &rel, &hash, &model, &dims, &(chunks.len() as i32)],
            )
            .await
            .map_err(|err| format!("record document failed: {err}"))?;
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
    ensure_vector_index(&client, &url, dims).await?;
    Ok(IndexOutcome { source_path: rel, status: "indexed".to_string(), chunks: chunks.len() })
}

pub async fn remove_source(project_path: &str, source_path: &str) -> Result<(), String> {
    let rel = source_rel_for(project_path, source_path)?;
    let key = project_key(project_path);
    let client = active_client().await?;
    let _guard = write_lock().lock().await;
    client
        .execute(
            "DELETE FROM llmwiki_source_chunks WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove chunks failed: {err}"))?;
    client
        .execute(
            "DELETE FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("remove document failed: {err}"))?;
    Ok(())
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
        if !existing.contains(&rel) {
            remove_source(project_path, &rel).await?;
            summary.removed += 1;
        }
    }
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
    let mut parts = BTreeSet::new();
    for term in source_query_term_list(&query.to_lowercase()) {
        let clean: String = term.literal.chars().filter(|c| c.is_alphanumeric()).collect();
        if clean.is_empty() {
            continue;
        }
        if clean.is_ascii() && clean.len() >= 4 {
            let stem = stem_source_word(&clean);
            parts.insert(format!("{}:*", &stem[..tsquery_prefix_len(stem.len())]));
        } else {
            parts.insert(clean);
        }
    }
    (!parts.is_empty()).then(|| parts.into_iter().collect::<Vec<_>>().join(" | "))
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
fn build_spans(hits: &[Hit], radius: i32, max_spans: usize) -> Vec<Span> {
    let mut by_source: BTreeMap<&str, Vec<(i32, i32, i32, f64)>> = BTreeMap::new();
    for hit in hits {
        by_source
            .entry(hit.source_path.as_str())
            .or_default()
            .push(if hit.chunk_index >= crate::commands::source_images::IMAGE_CHUNK_BASE {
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
    spans.truncate(max_spans);
    spans
}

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
             AND embedding_model = $3 AND dims = $4 ORDER BY {expr} <=> $5::text::{cast} LIMIT $6"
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
                 WHERE project_key = $1 AND source_path = $2 AND tsv @@ q ORDER BY ts_rank_cd(tsv, q) DESC LIMIT $4",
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
    let documents = indexed_documents(&client, &key).await?;
    if documents.is_empty() {
        return Ok(None);
    }

    let candidate_limit: i64 = 60;
    // Vector leg: only when the configured model matches indexed rows.
    let mut vector: Option<(String, i32, String)> = None;
    if let Some(cfg) = embedding.filter(|cfg| embedding_usable(cfg)) {
        let model = cfg.model.trim().to_string();
        let dims_row = client
            .query_opt(
                "SELECT dims FROM llmwiki_source_documents WHERE project_key = $1 AND embedding_model = $2 LIMIT 1",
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
    let tsquery = build_tsquery(query);
    if vector.is_none() && tsquery.is_none() {
        return Ok(None);
    }

    let mut fused: BTreeMap<(String, i32), f64> = BTreeMap::new();
    if let Some((model, dims, literal)) = vector.as_ref() {
        let (expr, cast) = vector_cast(*dims);
        let sql = format!(
            "SELECT source_path, chunk_index FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND embedding_model = $2 AND dims = $3 \
             ORDER BY {expr} <=> $4::text::{cast} LIMIT $5"
        );
        let rows = client
            .query(sql.as_str(), &[&key, model, dims, literal, &candidate_limit])
            .await
            .map_err(|err| format!("vector search failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry((row.get(0), row.get(1))).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    if let Some(tsquery) = tsquery.as_ref() {
        let rows = client
            .query(
                "SELECT source_path, chunk_index FROM llmwiki_source_chunks, to_tsquery('simple', $2) q \
                 WHERE project_key = $1 AND tsv @@ q ORDER BY ts_rank_cd(tsv, q) DESC LIMIT $3",
                &[&key, tsquery, &candidate_limit],
            )
            .await
            .map_err(|err| format!("keyword search failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry((row.get(0), row.get(1))).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    // Graph leg: chunks cited as evidence by facts about entities named in
    // the query. A graph error never fails the search.
    let graph = match crate::commands::knowledge_graph::graph_evidence(&client, &key, query, 15).await {
        Ok(graph) => graph,
        Err(err) => {
            eprintln!("[SourceIndex] knowledge graph leg skipped: {err}");
            None
        }
    };
    if let Some(graph) = graph.as_ref() {
        for (rank, (source_path, chunk_index, _)) in graph.chunks.iter().take(candidate_limit as usize).enumerate() {
            *fused.entry((source_path.clone(), *chunk_index)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let fact_reference = graph.as_ref().and_then(crate::commands::knowledge_graph::facts_reference);
    if fused.is_empty() {
        return Ok(Some(fact_reference.into_iter().collect()));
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
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));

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
    let mut current_needed: BTreeMap<String, f64> = BTreeMap::new();
    for hit in &hits {
        if let Some(by) = versions.get(&hit.source_path).and_then(|v| v.superseded_by.clone()) {
            if !hits.iter().any(|h| h.source_path == by) {
                let entry = current_needed.entry(by).or_insert(0.0);
                *entry = entry.max(hit.score);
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
    let spans = build_spans(&hits, radius, hits.len().max(seeds));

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
        for index in span.start..=span.end {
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
        let body = trim_text(body.trim(), MAX_SPAN_CHARS.min(remaining));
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
        let version_label = versions.get(&span.source_path).and_then(|v| v.label());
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
        title.push_str(&format!(" #{}", span.start));
        references.push(AgentReference {
            title,
            path: span.source_path.clone(),
            kind: "source".to_string(),
            snippet: Some(body),
            score: Some((span.score * 10_000.0).round() / 10_000.0),
            knowledge_context: None,
        });
    }
    Ok(Some(references))
}

// ── Tauri commands ──────────────────────────────────────────────────────

use crate::panic_guard::run_guarded_async;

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
mod tests {
    use super::*;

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
        assert!(chunks.len() >= 3, "{chunks:#?}");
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
    fn chunker_splits_text_without_structure() {
        let text = "word ".repeat(3_000);
        let chunks = chunk_source_text(&text);
        assert!(chunks.len() >= 6);
        assert!(chunks.iter().all(|c| c.heading_path.is_empty() && c.page_start.is_none()));
        assert!(chunks.iter().all(|c| c.content.chars().count() <= CHUNK_MAX_CHARS));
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
        let refs = hybrid_search(&key, "Is standard shipping free for an order?", None, &SourceSearchOptions { top_k: 3, max_chars: 8_000, prefer_paths: Vec::new() })
            .await
            .unwrap()
            .unwrap();
        let baseline = refs.iter().find(|r| r.path.ends_with("Baseline.docx")).expect("baseline passage");
        let update = refs.iter().find(|r| r.path.ends_with("Update.docx")).expect("current version brought in");
        assert!(baseline.title.contains("superseded by Northstar_Policy_Update.docx"), "{}", baseline.title);
        assert!(update.title.contains("current version"), "{}", update.title);
        assert!(update.snippet.as_deref().unwrap().contains("Rs 1999"));
        assert!(update.snippet.as_deref().unwrap().starts_with("[Document version: v2.0, effective 2026-12-01, current version]"));
        client.execute("DELETE FROM llmwiki_source_chunks WHERE project_key = $1", &[&key]).await.unwrap();
        client.execute("DELETE FROM llmwiki_source_documents WHERE project_key = $1", &[&key]).await.unwrap();
        set_active_config(None);
    }

    /// Deterministic bag-of-words embedding: texts sharing words get similar
    /// vectors, which is enough to exercise the vector leg end to end.
    fn fake_embedding(text: &str) -> Vec<f32> {
        let mut v = vec![0f32; 16];
        for word in text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 3) {
            let h = word.bytes().fold(7u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
            v[(h % 16) as usize] += 1.0;
        }
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
        v.into_iter().map(|x| x / norm).collect()
    }

    fn spawn_fake_embedding_server() -> String {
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
            &SourceSearchOptions { top_k: 5, max_chars: 12_000, prefer_paths: Vec::new() },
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
        assert!(hybrid_search(&project, "Ashoka", Some(&embedding), &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new() })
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
            &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new() },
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
}
