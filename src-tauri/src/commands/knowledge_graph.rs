//! Evidence-backed knowledge graph over indexed source chunks.
//!
//! The wiki graph links LLM-written summary pages with bare `[[links]]`, so it
//! knows *that* two things are related but not *what* the documents say about
//! them. This graph stores typed facts extracted from the source passages
//! themselves: `subject —predicate→ object`, each with the dates the source
//! states and **evidence edges to the exact chunks (and pages) it came from**.
//!
//! Retrieval links entities named in a question, pulls their facts, and feeds
//! the evidence chunks into the source passage search as a third ranking leg
//! next to vector and keyword search, plus a compact cited fact list.
//!
//! Every row carries `tenant_id` and `acl` columns so the enterprise phases
//! (multi-tenant service, permission-trimmed retrieval) build on this schema.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Client;

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::agent::tools::trim_text;
use crate::agent::types::AgentReference;
use crate::commands::source_index::{
    active_client, build_tsquery, page_label, project_key, sha256_hex, source_rel_for, write_lock,
};

const DEFAULT_TENANT: &str = "local";
const BATCH_TARGET_CHARS: usize = 6_000;
const EXTRACTION_CONCURRENCY: usize = 4;
const MAX_EXTRACTION_TOKENS: u32 = 8_000;
const MAX_ENTITIES_PER_BATCH: usize = 30;
const MAX_FACTS_PER_BATCH: usize = 50;
const MAX_LINKED_ENTITIES: i64 = 8;
const MAX_FACT_REFERENCE_CHARS: usize = 5_000;
const RRF_K: f64 = 60.0;

const ENTITY_TYPES: &[&str] = &[
    "person", "organization", "place", "event", "product", "project", "concept", "document", "role",
    "other",
];

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_kg_entities (
    id            bigserial PRIMARY KEY,
    tenant_id     text        NOT NULL DEFAULT 'local',
    project_key   text        NOT NULL,
    canonical_key text        NOT NULL,
    name          text        NOT NULL,
    entity_type   text        NOT NULL,
    aliases       text[]      NOT NULL DEFAULT '{}',
    alias_keys    text[]      NOT NULL DEFAULT '{}',
    description   text        NOT NULL DEFAULT '',
    mention_count integer     NOT NULL DEFAULT 0,
    acl           text[]      NOT NULL DEFAULT '{}',
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    UNIQUE (project_key, canonical_key)
);
ALTER TABLE llmwiki_kg_entities ADD COLUMN IF NOT EXISTS search_text text NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS llmwiki_kg_entities_names ON llmwiki_kg_entities
    USING gin (to_tsvector('simple', search_text));
CREATE TABLE IF NOT EXISTS llmwiki_kg_facts (
    id           bigserial PRIMARY KEY,
    tenant_id    text        NOT NULL DEFAULT 'local',
    project_key  text        NOT NULL,
    fact_key     text        NOT NULL,
    subject_id   bigint      NOT NULL REFERENCES llmwiki_kg_entities(id) ON DELETE CASCADE,
    predicate    text        NOT NULL,
    object_id    bigint      REFERENCES llmwiki_kg_entities(id) ON DELETE CASCADE,
    object_value text,
    statement    text        NOT NULL,
    valid_from   text,
    valid_to     text,
    confidence   real        NOT NULL DEFAULT 0.7,
    acl          text[]      NOT NULL DEFAULT '{}',
    created_at   timestamptz NOT NULL DEFAULT now(),
    invalid_at   timestamptz,
    UNIQUE (project_key, fact_key)
);
CREATE INDEX IF NOT EXISTS llmwiki_kg_facts_subject ON llmwiki_kg_facts (project_key, subject_id);
CREATE INDEX IF NOT EXISTS llmwiki_kg_facts_object ON llmwiki_kg_facts (project_key, object_id);
CREATE INDEX IF NOT EXISTS llmwiki_kg_facts_statement ON llmwiki_kg_facts
    USING gin (to_tsvector('simple', statement));
CREATE TABLE IF NOT EXISTS llmwiki_kg_evidence (
    fact_id     bigint  NOT NULL REFERENCES llmwiki_kg_facts(id) ON DELETE CASCADE,
    project_key text    NOT NULL,
    source_path text    NOT NULL,
    chunk_index integer NOT NULL,
    quote       text    NOT NULL DEFAULT '',
    PRIMARY KEY (fact_id, source_path, chunk_index)
);
CREATE INDEX IF NOT EXISTS llmwiki_kg_evidence_source ON llmwiki_kg_evidence (project_key, source_path);
CREATE TABLE IF NOT EXISTS llmwiki_kg_sources (
    project_key  text        NOT NULL,
    source_path  text        NOT NULL,
    content_hash text        NOT NULL,
    model        text        NOT NULL,
    entities     integer     NOT NULL,
    facts        integer     NOT NULL,
    built_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, source_path)
);
ALTER TABLE llmwiki_kg_sources ADD COLUMN IF NOT EXISTS figures_hash text NOT NULL DEFAULT '';
"#;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    static READY: OnceLock<Mutex<BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    client
        .batch_execute(SCHEMA_SQL)
        .await
        .map_err(|err| db_error("Could not prepare knowledge graph schema", err))?;
    if let Ok(mut set) = READY.get_or_init(Default::default).lock() {
        set.insert(id);
    }
    Ok(())
}

/// Spelling-tolerant matching key for transliterated names: "Pulakeshin"
/// and "Pulakesin", "Harshavardhan" and "Harshavardhana" (via the name
/// check) or "Vatapi"/"Vaatapi" compare equal. Vowel runs other than the
/// listed pairs are kept, so regnal numerals ("ii", "iii") stay distinct.
/// Must match `sql_phonetic`.
pub(crate) fn phonetic_key(canonical: &str) -> String {
    let replaced = canonical
        .replace("sh", "s")
        .replace("aa", "a")
        .replace("ee", "i")
        .replace("oo", "u")
        .replace('w', "v");
    let mut out = String::with_capacity(replaced.len());
    let mut previous: Option<char> = None;
    for c in replaced.chars() {
        let collapsible = c.is_ascii_lowercase() && !"aeioux".contains(c);
        if collapsible && previous == Some(c) {
            continue;
        }
        out.push(c);
        previous = Some(c);
    }
    out
}

/// SQL expression equivalent to `phonetic_key` for a column.
fn sql_phonetic(column: &str) -> String {
    format!(
        "regexp_replace(replace(replace(replace(replace(replace({column}, 'sh', 's'), 'aa', 'a'), 'ee', 'i'), 'oo', 'u'), 'w', 'v'), '([b-df-hj-np-tv-wyz])\\1+', '\\1', 'g')"
    )
}

/// OR full-text query from the question's content words, excluding words in
/// `exclude` (linked entity names), short words and roman numerals.
fn graph_tsquery(query: &str, exclude: &BTreeSet<String>) -> Option<String> {
    let words: Vec<String> = crate::agent::tools::source_query_term_list(&query.to_lowercase())
        .into_iter()
        .map(|term| term.literal)
        .filter(|word| word.chars().count() >= 3)
        .filter(|word| !is_roman_numeral(word))
        .filter(|word| !exclude.contains(word) && !exclude.contains(&canonical_key(word)))
        .collect();
    build_tsquery(&words.join(" "))
}

/// Strict roman numeral check (up to 3999): the word must re-encode to
/// itself, so "ii" and "xiv" qualify but "mild" or "civil" do not.
fn is_roman_numeral(word: &str) -> bool {
    let value_of = |c: char| match c {
        'i' => Some(1),
        'v' => Some(5),
        'x' => Some(10),
        'l' => Some(50),
        'c' => Some(100),
        'd' => Some(500),
        'm' => Some(1000),
        _ => None,
    };
    let Some(values) = word.chars().map(value_of).collect::<Option<Vec<u32>>>() else {
        return false;
    };
    if values.is_empty() {
        return false;
    }
    let mut total = 0u32;
    for (i, value) in values.iter().enumerate() {
        if values.get(i + 1).is_some_and(|next| next > value) {
            total = total.wrapping_sub(*value);
        } else {
            total = total.wrapping_add(*value);
        }
    }
    if total == 0 || total >= 4000 {
        return false;
    }
    const TABLE: [(u32, &str); 13] = [
        (1000, "m"), (900, "cm"), (500, "d"), (400, "cd"), (100, "c"), (90, "xc"),
        (50, "l"), (40, "xl"), (10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i"),
    ];
    let mut rest = total;
    let mut encoded = String::new();
    for (value, numeral) in TABLE {
        while rest >= value {
            encoded.push_str(numeral);
            rest -= value;
        }
    }
    encoded == word
}

/// Postgres errors display as "db error"; include the server's message.
fn db_error(context: &str, err: tokio_postgres::Error) -> String {
    match err.as_db_error() {
        Some(db) => format!("{context}: {}", db.message()),
        None => format!("{context}: {err}"),
    }
}

// ── Normalisation ───────────────────────────────────────────────────────

/// Canonical key for entity matching: lowercase, punctuation removed,
/// whitespace collapsed, leading article dropped. Roman numerals and
/// numbers are kept, so "Pulakesin I" and "Pulakesin II" stay distinct.
pub(crate) fn canonical_key(name: &str) -> String {
    let lowered = name.to_lowercase();
    let cleaned: String = lowered
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let words = match words.first() {
        Some(&"the") if words.len() > 1 => &words[1..],
        _ => &words[..],
    };
    words.join(" ")
}

fn normalize_predicate(predicate: &str) -> String {
    let key = canonical_key(predicate).replace(' ', "_");
    if key.is_empty() {
        "related_to".to_string()
    } else {
        key.chars().take(60).collect()
    }
}

fn normalize_type(entity_type: &str) -> String {
    let lower = entity_type.trim().to_lowercase();
    let lower = match lower.as_str() {
        "organisation" | "company" | "institution" | "dynasty" | "kingdom" | "empire" => "organization",
        "location" | "city" | "region" | "country" => "place",
        "people" | "ruler" | "king" => "person",
        other => other,
    };
    if ENTITY_TYPES.contains(&lower) {
        lower.to_string()
    } else {
        "other".to_string()
    }
}

// ── Extraction ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct ExtractedEntity {
    pub name: String,
    #[serde(rename = "type")]
    pub entity_type: String,
    pub aliases: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct ExtractedFact {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub object_is_entity: Option<bool>,
    pub date: String,
    pub statement: String,
    pub chunk: Option<i64>,
    pub quote: String,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Extraction {
    pub entities: Vec<ExtractedEntity>,
    pub facts: Vec<ExtractedFact>,
}

#[derive(Debug, Clone)]
pub(crate) struct ChunkText {
    pub index: i32,
    pub heading: String,
    pub page: Option<i32>,
    pub content: String,
}

const EXTRACTION_SYSTEM: &str = "You build an evidence-backed knowledge graph from document passages. \
Extract the named entities and the factual relations the passages state. Use only what the passages say; \
never add outside knowledge. Return compact JSON only, no Markdown:\n\
{\"entities\":[{\"name\":\"...\",\"type\":\"person|organization|place|event|product|project|concept|document|role|other\",\"aliases\":[\"...\"],\"description\":\"one sentence from the text\"}],\
\"facts\":[{\"subject\":\"entity name\",\"predicate\":\"short_verb_phrase\",\"object\":\"entity name or value\",\"object_is_entity\":true,\"date\":\"date or period as stated, else empty\",\
\"statement\":\"one self-contained sentence stating the fact\",\"chunk\":<chunk number>,\"quote\":\"short exact quote supporting it\",\"confidence\":0.0-1.0}]}\n\
Rules: use full proper names and keep regnal numbers and versions (\"Pulakesin II\", \"PRD v2.1\"); list other spellings as aliases; \
prefer specific predicates (defeated, founded, ruled, owns, authored, requires, part_of, succeeded, located_in); \
every fact must cite the chunk number it comes from and quote it exactly; skip generic or trivial facts.";

pub(crate) fn batch_chunks(chunks: &[ChunkText]) -> Vec<Vec<ChunkText>> {
    let mut batches = Vec::new();
    let mut current: Vec<ChunkText> = Vec::new();
    let mut size = 0usize;
    for chunk in chunks {
        let len = chunk.content.chars().count();
        if !current.is_empty() && size + len > BATCH_TARGET_CHARS {
            batches.push(std::mem::take(&mut current));
            size = 0;
        }
        size += len;
        current.push(chunk.clone());
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn extraction_prompt(title: &str, batch: &[ChunkText]) -> String {
    let mut out = format!("Document: {title}\n\n");
    for chunk in batch {
        out.push_str(&format!("[chunk {}]", chunk.index));
        if !chunk.heading.is_empty() {
            out.push_str(&format!(" section: {}", chunk.heading));
        }
        if let Some(page) = chunk.page {
            out.push_str(&format!(" page: {page}"));
        }
        out.push('\n');
        out.push_str(&chunk.content);
        out.push_str("\n\n");
    }
    out.push_str(&format!(
        "Return at most {MAX_ENTITIES_PER_BATCH} entities and {MAX_FACTS_PER_BATCH} facts as JSON."
    ));
    out
}

/// Parse the model's extraction output leniently (code fences, prose around
/// the JSON). Facts with unknown chunk numbers or missing subjects are
/// dropped; counts are capped.
pub(crate) fn parse_extraction(raw: &str, valid_chunks: &BTreeSet<i32>) -> Result<Extraction, String> {
    let start = raw.find('{').ok_or("extraction returned no JSON object")?;
    let end = raw.rfind('}').ok_or("extraction returned no JSON object")?;
    if end <= start {
        return Err("extraction returned no JSON object".to_string());
    }
    let value: Value = serde_json::from_str(&raw[start..=end])
        .map_err(|err| format!("extraction JSON invalid: {err}"))?;
    let mut extraction: Extraction =
        serde_json::from_value(value).map_err(|err| format!("extraction JSON shape invalid: {err}"))?;
    extraction.entities.retain(|e| !canonical_key(&e.name).is_empty());
    extraction.entities.truncate(MAX_ENTITIES_PER_BATCH);
    let fallback_chunk = valid_chunks.iter().next().copied();
    for fact in &mut extraction.facts {
        let chunk = fact.chunk.and_then(|c| i32::try_from(c).ok());
        fact.chunk = match chunk {
            Some(c) if valid_chunks.contains(&c) => Some(c as i64),
            _ if valid_chunks.len() == 1 => fallback_chunk.map(i64::from),
            _ => None,
        };
    }
    extraction.facts.retain(|f| {
        f.chunk.is_some()
            && !canonical_key(&f.subject).is_empty()
            && !f.object.trim().is_empty()
            && !f.statement.trim().is_empty()
    });
    extraction.facts.truncate(MAX_FACTS_PER_BATCH);
    Ok(extraction)
}

async fn extract_batch(client: &LlmClient, title: &str, batch: &[ChunkText]) -> Result<Extraction, String> {
    let valid: BTreeSet<i32> = batch.iter().map(|c| c.index).collect();
    let prompt = extraction_prompt(title, batch);
    let mut last_err = String::new();
    for attempt in 0..2 {
        match client.generate_text(EXTRACTION_SYSTEM, &prompt, &[]).await {
            Ok(raw) => match parse_extraction(&raw, &valid) {
                Ok(extraction) => return Ok(extraction),
                Err(err) => last_err = err,
            },
            Err(err) => last_err = err,
        }
        if attempt == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        }
    }
    Err(last_err)
}

// ── Progress ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildProgress {
    /// `idle`, `running`, `done` or `error`.
    pub state: String,
    pub current_source: Option<String>,
    pub sources_done: usize,
    pub sources_total: usize,
    pub batches_done: usize,
    pub batches_total: usize,
    pub errors: Vec<String>,
}

fn progress_map() -> &'static Mutex<HashMap<String, BuildProgress>> {
    static MAP: OnceLock<Mutex<HashMap<String, BuildProgress>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

fn update_progress(key: &str, f: impl FnOnce(&mut BuildProgress)) {
    if let Ok(mut map) = progress_map().lock() {
        f(map.entry(key.to_string()).or_default());
    }
}

fn progress_for(key: &str) -> BuildProgress {
    progress_map()
        .lock()
        .ok()
        .and_then(|map| map.get(key).cloned())
        .unwrap_or_else(|| BuildProgress { state: "idle".to_string(), ..BuildProgress::default() })
}

// ── Building ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceGraphOutcome {
    pub source_path: String,
    /// `built`, `unchanged`, or `not_indexed`.
    pub status: String,
    pub entities: usize,
    pub facts: usize,
    pub failed_batches: usize,
}

async fn load_chunks(client: &Client, key: &str, rel: &str) -> Result<Vec<ChunkText>, String> {
    let rows = client
        .query(
            "SELECT chunk_index, heading_path, page_start, content FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND source_path = $2 ORDER BY chunk_index",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("load chunks failed: {err}"))?;
    Ok(rows
        .into_iter()
        .map(|row| ChunkText { index: row.get(0), heading: row.get(1), page: row.get(2), content: row.get(3) })
        .collect())
}

/// Extract and store the graph for one indexed source. The source must be in
/// the passage index first (the graph cites its chunks).
pub async fn build_source_graph(
    project_path: &str,
    source_path: &str,
    llm: &LlmConfig,
    force: bool,
) -> Result<SourceGraphOutcome, String> {
    if !llm.is_usable_for_backend_http() {
        return Err("Configure a chat model with an API key to build the knowledge graph".to_string());
    }
    let rel = source_rel_for(project_path, source_path)?;
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;

    let Some(doc) = client
        .query_opt(
            "SELECT content_hash FROM llmwiki_source_documents WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("source lookup failed: {err}"))?
    else {
        return Ok(SourceGraphOutcome { source_path: rel, status: "not_indexed".to_string(), entities: 0, facts: 0, failed_batches: 0 });
    };
    let content_hash: String = doc.get(0);
    // Figures are tracked separately: when only they change, only the figure
    // passages are extracted and merged into the existing graph.
    let figures: String = client
        .query_one(
            "SELECT COALESCE(string_agg(md5(content), ',' ORDER BY chunk_index), '') FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND source_path = $2 AND kind = 'image'",
            &[&key, &rel],
        )
        .await
        .map_err(|err| db_error("figure lookup failed", err))?
        .get(0);
    let figures_hash = if figures.is_empty() { String::new() } else { sha256_hex(&figures) };
    let model = llm.model.trim().to_string();
    let mut from_chunk = 0i32;
    if !force {
        if let Some(row) = client
            .query_opt(
                "SELECT content_hash, model, entities, facts, figures_hash FROM llmwiki_kg_sources WHERE project_key = $1 AND source_path = $2",
                &[&key, &rel],
            )
            .await
            .map_err(|err| format!("graph lookup failed: {err}"))?
        {
            let (hash, built_model, entities, facts, built_figures): (String, String, i32, i32, String) =
                (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
            if hash == content_hash && built_model == model {
                if built_figures == figures_hash {
                    return Ok(SourceGraphOutcome {
                        source_path: rel,
                        status: "unchanged".to_string(),
                        entities: entities as usize,
                        facts: facts as usize,
                        failed_batches: 0,
                    });
                }
                from_chunk = crate::commands::source_images::IMAGE_CHUNK_BASE;
            }
        }
    }

    let chunks: Vec<ChunkText> = load_chunks(&client, &key, &rel)
        .await?
        .into_iter()
        .filter(|chunk| chunk.index >= from_chunk)
        .collect();
    let batches = batch_chunks(&chunks);
    update_progress(&key, |p| {
        p.current_source = Some(rel.clone());
        p.batches_done = 0;
        p.batches_total = batches.len();
    });
    let title = std::path::Path::new(&rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&rel)
        .to_string();
    let mut config = llm.clone();
    config.max_tokens = Some(config.max_tokens.unwrap_or(MAX_EXTRACTION_TOKENS).max(MAX_EXTRACTION_TOKENS));
    config.streaming_enabled = Some(false);
    let llm_client = std::sync::Arc::new(LlmClient::new(config)?);
    let batch_count = batches.len();
    let tasks: Vec<_> = batches
        .into_iter()
        .map(|batch| {
            let client = llm_client.clone();
            let title = title.clone();
            let key = key.clone();
            async move {
                let result = extract_batch(&client, &title, &batch).await;
                update_progress(&key, |p| p.batches_done += 1);
                result
            }
        })
        .collect();
    let results: Vec<Result<Extraction, String>> =
        stream::iter(tasks).buffer_unordered(EXTRACTION_CONCURRENCY).collect().await;
    let failed = results.iter().filter(|r| r.is_err()).count();
    if batch_count > 0 && failed * 2 > batch_count {
        let first = results.iter().find_map(|r| r.as_ref().err().cloned()).unwrap_or_default();
        return Err(format!("{failed} of {batch_count} extraction batches failed: {first}"));
    }
    let extractions: Vec<Extraction> = results.into_iter().filter_map(Result::ok).collect();
    let (entities, facts) = store_extractions(&client, &key, &rel, &extractions, from_chunk).await?;
    client
        .execute(
            "INSERT INTO llmwiki_kg_sources (project_key, source_path, content_hash, model, entities, facts, figures_hash, built_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,now()) ON CONFLICT (project_key, source_path) DO UPDATE SET \
             content_hash = EXCLUDED.content_hash, model = EXCLUDED.model, entities = EXCLUDED.entities, \
             facts = EXCLUDED.facts, figures_hash = EXCLUDED.figures_hash, built_at = now()",
            &[&key, &rel, &content_hash, &model, &(entities as i32), &(facts as i32), &figures_hash],
        )
        .await
        .map_err(|err| format!("record graph build failed: {err}"))?;
    let status = if from_chunk > 0 { "figures_added" } else { "built" };
    Ok(SourceGraphOutcome { source_path: rel, status: status.to_string(), entities, facts, failed_batches: failed })
}

/// Replace this source's contribution to the graph with new extractions,
/// inside one transaction. Entities are shared across sources and merged by
/// canonical name or alias; facts are deduplicated by subject, predicate and
/// object; orphaned facts and entities are removed.
pub(crate) async fn store_extractions(
    client: &Client,
    key: &str,
    rel: &str,
    extractions: &[Extraction],
    from_chunk: i32,
) -> Result<(usize, usize), String> {
    let _guard = write_lock().lock().await;
    client.batch_execute("BEGIN").await.map_err(|err| format!("graph transaction failed: {err}"))?;
    let result = store_extractions_inner(client, key, rel, extractions, from_chunk).await;
    match result {
        Ok(counts) => {
            client.batch_execute("COMMIT").await.map_err(|err| format!("graph commit failed: {err}"))?;
            Ok(counts)
        }
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Err(err)
        }
    }
}

async fn store_extractions_inner(
    client: &Client,
    key: &str,
    rel: &str,
    extractions: &[Extraction],
    from_chunk: i32,
) -> Result<(usize, usize), String> {
    let db = |err: tokio_postgres::Error| db_error("graph write failed", err);
    // Replace this source's evidence from `from_chunk` on (0 = everything;
    // IMAGE_CHUNK_BASE = only figure passages).
    client
        .execute(
            "DELETE FROM llmwiki_kg_evidence WHERE project_key = $1 AND source_path = $2 AND chunk_index >= $3",
            &[&key, &rel, &from_chunk],
        )
        .await
        .map_err(db)?;
    client
        .execute(
            "DELETE FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND NOT EXISTS \
             (SELECT 1 FROM llmwiki_kg_evidence e WHERE e.fact_id = f.id)",
            &[&key],
        )
        .await
        .map_err(db)?;

    let mut ids: HashMap<String, i64> = HashMap::new();
    let mut touched_entities: BTreeSet<i64> = BTreeSet::new();
    for extraction in extractions {
        for entity in &extraction.entities {
            let id = upsert_entity(client, key, entity).await?;
            ids.insert(canonical_key(&entity.name), id);
            for alias in &entity.aliases {
                let alias_key = canonical_key(alias);
                if !alias_key.is_empty() {
                    ids.entry(alias_key).or_insert(id);
                }
            }
            touched_entities.insert(id);
        }
    }

    let mut fact_ids: BTreeSet<i64> = BTreeSet::new();
    for extraction in extractions {
        for fact in &extraction.facts {
            let subject_key = canonical_key(&fact.subject);
            let subject_id = match ids.get(&subject_key) {
                Some(id) => *id,
                None => {
                    let id = upsert_entity(
                        client,
                        key,
                        &ExtractedEntity { name: fact.subject.clone(), entity_type: "other".into(), ..Default::default() },
                    )
                    .await?;
                    ids.insert(subject_key.clone(), id);
                    id
                }
            };
            let object_key = canonical_key(&fact.object);
            let object_id = if fact.object_is_entity.unwrap_or_else(|| ids.contains_key(&object_key)) {
                match ids.get(&object_key) {
                    Some(id) => Some(*id),
                    None if !object_key.is_empty() => {
                        let id = upsert_entity(
                            client,
                            key,
                            &ExtractedEntity { name: fact.object.clone(), entity_type: "other".into(), ..Default::default() },
                        )
                        .await?;
                        ids.insert(object_key.clone(), id);
                        Some(id)
                    }
                    None => None,
                }
            } else {
                None
            };
            let predicate = normalize_predicate(&fact.predicate);
            let object_value = object_id.is_none().then(|| trim_text(fact.object.trim(), 300));
            let fact_key = sha256_hex(&format!(
                "{subject_id}|{predicate}|{}",
                object_id.map(|id| id.to_string()).unwrap_or_else(|| canonical_key(&fact.object))
            ));
            let date = Some(fact.date.trim().to_string()).filter(|d| !d.is_empty());
            let confidence = fact.confidence.unwrap_or(0.7).clamp(0.0, 1.0) as f32;
            let statement = trim_text(fact.statement.trim(), 400);
            let row = client
                .query_one(
                    "INSERT INTO llmwiki_kg_facts (tenant_id, project_key, fact_key, subject_id, predicate, object_id, \
                     object_value, statement, valid_from, confidence) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) \
                     ON CONFLICT (project_key, fact_key) DO UPDATE SET confidence = GREATEST(llmwiki_kg_facts.confidence, EXCLUDED.confidence), \
                     valid_from = COALESCE(llmwiki_kg_facts.valid_from, EXCLUDED.valid_from) RETURNING id",
                    &[&DEFAULT_TENANT, &key, &fact_key, &subject_id, &predicate, &object_id, &object_value, &statement, &date, &confidence],
                )
                .await
                .map_err(db)?;
            let fact_id: i64 = row.get(0);
            fact_ids.insert(fact_id);
            let chunk = fact.chunk.unwrap_or(0) as i32;
            client
                .execute(
                    "INSERT INTO llmwiki_kg_evidence (fact_id, project_key, source_path, chunk_index, quote) \
                     VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING",
                    &[&fact_id, &key, &rel, &chunk, &trim_text(fact.quote.trim(), 300)],
                )
                .await
                .map_err(db)?;
            touched_entities.insert(subject_id);
            if let Some(id) = object_id {
                touched_entities.insert(id);
            }
        }
    }
    client
        .execute(
            "DELETE FROM llmwiki_kg_entities n WHERE n.project_key = $1 AND NOT EXISTS \
             (SELECT 1 FROM llmwiki_kg_facts f WHERE f.subject_id = n.id OR f.object_id = n.id)",
            &[&key],
        )
        .await
        .map_err(db)?;
    let live_entities = client
        .query_one(
            "SELECT count(DISTINCT n.id) FROM llmwiki_kg_entities n JOIN llmwiki_kg_facts f \
             ON (f.subject_id = n.id OR f.object_id = n.id) JOIN llmwiki_kg_evidence e ON e.fact_id = f.id \
             WHERE n.project_key = $1 AND e.source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(db)?
        .get::<_, i64>(0);
    let _ = fact_ids;
    let source_facts = client
        .query_one(
            "SELECT count(DISTINCT fact_id) FROM llmwiki_kg_evidence WHERE project_key = $1 AND source_path = $2",
            &[&key, &rel],
        )
        .await
        .map_err(db)?
        .get::<_, i64>(0);
    Ok((live_entities as usize, source_facts as usize))
}

async fn upsert_entity(client: &Client, key: &str, entity: &ExtractedEntity) -> Result<i64, String> {
    let canonical = canonical_key(&entity.name);
    let aliases: Vec<String> = entity
        .aliases
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty() && canonical_key(a) != canonical)
        .take(10)
        .collect();
    let alias_keys: Vec<String> = aliases.iter().map(|a| canonical_key(a)).collect();
    let entity_type = normalize_type(&entity.entity_type);
    let description = trim_text(entity.description.trim(), 400);
    // An existing entity whose name or alias matches this name or any alias.
    let mut probe = alias_keys.clone();
    probe.push(canonical.clone());
    if let Some(row) = client
        .query_opt(
            "SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 AND (canonical_key = ANY($2) OR alias_keys && $2) \
             ORDER BY (canonical_key = $3) DESC, mention_count DESC LIMIT 1",
            &[&key, &probe, &canonical],
        )
        .await
        .map_err(|err| format!("entity lookup failed: {err}"))?
    {
        let id: i64 = row.get(0);
        client
            .execute(
                "UPDATE llmwiki_kg_entities SET \
                 aliases = ARRAY(SELECT DISTINCT unnest(aliases || $2::text[])), \
                 alias_keys = ARRAY(SELECT DISTINCT unnest(alias_keys || $3::text[])), \
                 description = CASE WHEN description = '' THEN $4 ELSE description END, \
                 entity_type = CASE WHEN entity_type = 'other' THEN $5 ELSE entity_type END, \
                 mention_count = mention_count + 1, updated_at = now() WHERE id = $1",
                &[&id, &aliases, &alias_keys, &description, &entity_type],
            )
            .await
            .map_err(|err| db_error("entity update failed", err))?;
        client
            .execute(
                "UPDATE llmwiki_kg_entities SET search_text = name || ' ' || array_to_string(aliases, ' ') WHERE id = $1",
                &[&id],
            )
            .await
            .map_err(|err| format!("entity update failed: {err}"))?;
        return Ok(id);
    }
    let row = client
        .query_one(
            "INSERT INTO llmwiki_kg_entities (tenant_id, project_key, canonical_key, name, entity_type, aliases, alias_keys, description, search_text, mention_count) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,1) RETURNING id",
            &[&DEFAULT_TENANT, &key, &canonical, &entity.name.trim(), &entity_type, &aliases, &alias_keys, &description, &format!("{} {}", entity.name.trim(), aliases.join(" "))],
        )
        .await
        .map_err(|err| format!("entity insert failed: {err}"))?;
    Ok(row.get(0))
}

/// Remove a deleted source's evidence, and any facts and entities it alone
/// supported.
pub async fn remove_source_graph(project_path: &str, source_path: &str) -> Result<(), String> {
    let rel = source_rel_for(project_path, source_path)?;
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    store_extractions(&client, &key, &rel, &[], 0).await?;
    client
        .execute("DELETE FROM llmwiki_kg_sources WHERE project_key = $1 AND source_path = $2", &[&key, &rel])
        .await
        .map_err(|err| format!("graph source delete failed: {err}"))?;
    Ok(())
}

/// Build the graph for every indexed source of a project, in the background.
/// Returns immediately; poll `graph_status` for progress.
/// Optional figure step run before graph extraction for each source.
#[derive(Clone)]
pub struct FigureStep {
    pub vision: LlmConfig,
    pub embedding: crate::commands::search::SearchEmbeddingConfig,
}

/// Index a source's figures (when enabled) and then build its graph.
pub async fn enrich_source(
    project_path: &str,
    source_path: &str,
    llm: &LlmConfig,
    figures: Option<&FigureStep>,
    force: bool,
) -> Result<SourceGraphOutcome, String> {
    let images_enabled = crate::commands::source_index::active_config().is_some_and(|cfg| cfg.images);
    if let (true, Some(step)) = (images_enabled, figures) {
        if let Err(err) = crate::commands::source_images::index_source_images(
            project_path,
            source_path,
            &step.vision,
            &step.embedding,
            force,
        )
        .await
        {
            eprintln!("[KnowledgeGraph] figure indexing skipped for {source_path}: {err}");
        }
    }
    build_source_graph(project_path, source_path, llm, force).await
}

pub fn start_project_build(
    project_path: String,
    llm: LlmConfig,
    figures: Option<FigureStep>,
    force: bool,
) -> Result<(), String> {
    let key = project_key(&project_path);
    if progress_for(&key).state == "running" {
        return Err("A knowledge graph build is already running for this project".to_string());
    }
    update_progress(&key, |p| {
        *p = BuildProgress { state: "running".to_string(), ..BuildProgress::default() };
    });
    tauri::async_runtime::spawn(async move {
        let result: Result<(), String> = async {
            let client = active_client().await?;
            ensure_schema(&client).await?;
            let rows = client
                .query(
                    "SELECT source_path FROM llmwiki_source_documents WHERE project_key = $1 ORDER BY source_path",
                    &[&key],
                )
                .await
                .map_err(|err| format!("list sources failed: {err}"))?;
            let sources: Vec<String> = rows.into_iter().map(|row| row.get(0)).collect();
            update_progress(&key, |p| p.sources_total = sources.len());
            for source in sources {
                match enrich_source(&project_path, &source, &llm, figures.as_ref(), force).await {
                    Ok(_) => {}
                    Err(err) => update_progress(&key, |p| p.errors.push(format!("{source}: {err}"))),
                }
                update_progress(&key, |p| p.sources_done += 1);
            }
            Ok(())
        }
        .await;
        update_progress(&key, |p| {
            p.current_source = None;
            match result {
                Ok(()) => p.state = if p.errors.is_empty() { "done".into() } else { "error".into() },
                Err(err) => {
                    p.state = "error".into();
                    p.errors.push(err);
                }
            }
        });
    });
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphStatus {
    pub entities: i64,
    pub facts: i64,
    pub sources_built: i64,
    pub sources_indexed: i64,
    pub progress: BuildProgress,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub async fn graph_status(project_path: &str) -> GraphStatus {
    let key = project_key(project_path);
    let mut status = GraphStatus { progress: progress_for(&key), ..GraphStatus::default() };
    let result: Result<(), String> = async {
        let client = active_client().await?;
        ensure_schema(&client).await?;
        let count = |sql: &'static str| {
            let client = client.clone();
            let key = key.clone();
            async move {
                client
                    .query_one(sql, &[&key])
                    .await
                    .map(|row| row.get::<_, i64>(0))
                    .map_err(|err| format!("graph status failed: {err}"))
            }
        };
        status.entities = count("SELECT count(*) FROM llmwiki_kg_entities WHERE project_key = $1").await?;
        status.facts = count("SELECT count(*) FROM llmwiki_kg_facts WHERE project_key = $1 AND invalid_at IS NULL").await?;
        status.sources_built = count("SELECT count(*) FROM llmwiki_kg_sources WHERE project_key = $1").await?;
        status.sources_indexed = count("SELECT count(*) FROM llmwiki_source_documents WHERE project_key = $1").await?;
        Ok(())
    }
    .await;
    if let Err(err) = result {
        status.error = Some(err);
    }
    status
}

// ── Retrieval ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GraphFact {
    pub subject: String,
    pub subject_type: String,
    pub predicate: String,
    pub object: String,
    /// `None` when the object is a value rather than an entity.
    pub object_type: Option<String>,
    pub statement: String,
    pub date: Option<String>,
    pub confidence: f32,
    pub evidence: Vec<GraphEvidenceRef>,
    /// Every source of this fact is a superseded document version.
    pub superseded_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GraphEvidenceRef {
    pub source_path: String,
    pub chunk_index: i32,
    pub page: Option<i32>,
    pub quote: String,
    /// Image file when the evidence is a figure passage.
    pub media_path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEvidence {
    pub entities: Vec<String>,
    pub facts: Vec<GraphFact>,
    /// Evidence chunks ranked by how many linked facts cite them.
    #[serde(skip)]
    pub chunks: Vec<(String, i32, f64)>,
}

/// Entities named in a query: whole-name matches on a spelling-tolerant
/// key (longest first), else a word search over names.
pub(crate) async fn link_entities(client: &Client, key: &str, query: &str) -> Result<Vec<(i64, String)>, String> {
    // Whole-name matching on a spelling-tolerant key (see `phonetic_key`),
    // longest names first.
    let padded = format!(" {} ", phonetic_key(&canonical_key(query)));
    let mut linked: Vec<(i64, String)> = client
        .query(
            &format!(
                "SELECT id, name FROM llmwiki_kg_entities WHERE project_key = $1 AND ( \
                   position(' ' || {} || ' ' IN $2) > 0 OR \
                   EXISTS (SELECT 1 FROM unnest(alias_keys) a WHERE position(' ' || {} || ' ' IN $2) > 0)) \
                 ORDER BY length(canonical_key) DESC, mention_count DESC LIMIT $3",
                sql_phonetic("canonical_key"),
                sql_phonetic("a")
            ),
            &[&key, &padded, &MAX_LINKED_ENTITIES],
        )
        .await
        .map_err(|err| format!("entity linking failed: {err}"))?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let full_tsquery = graph_tsquery(query, &BTreeSet::new());
    // Word search over entity names only when no whole name matched, so a
    // numeral such as "II" cannot pull in every king with that number.
    if linked.is_empty() {
        if let Some(tsquery) = full_tsquery.as_deref() {
            let rows = client
                .query(
                    "SELECT id, name FROM llmwiki_kg_entities WHERE project_key = $1 AND \
                     to_tsvector('simple', search_text) @@ to_tsquery('simple', $2) \
                     ORDER BY mention_count DESC LIMIT $3",
                    &[&key, &tsquery, &5i64],
                )
                .await
                .map_err(|err| format!("entity search failed: {err}"))?;
            linked.extend(rows.into_iter().map(|row| (row.get(0), row.get(1))));
        }
    }
    Ok(linked)
}

/// Link entities named in the query, then return their facts with evidence.
/// `Ok(None)` when the project has no graph.
pub async fn graph_evidence(
    client: &Client,
    key: &str,
    query: &str,
    max_facts: i64,
) -> Result<Option<GraphEvidence>, String> {
    ensure_schema(client).await?;
    let has_graph = client
        .query_one("SELECT EXISTS (SELECT 1 FROM llmwiki_kg_entities WHERE project_key = $1)", &[&key])
        .await
        .map_err(|err| format!("graph check failed: {err}"))?
        .get::<_, bool>(0);
    if !has_graph {
        return Ok(None);
    }
    let linked = link_entities(client, key, query).await?;
    let full_tsquery = graph_tsquery(query, &BTreeSet::new());
    if linked.is_empty() && full_tsquery.is_none() {
        return Ok(Some(GraphEvidence::default()));
    }
    // Words of the question that are not part of a linked name ("defeat",
    // "owns") decide which of an entity's facts answer it.
    let name_words: BTreeSet<String> = linked
        .iter()
        .flat_map(|(_, name)| canonical_key(name).split(' ').map(str::to_string).collect::<Vec<_>>())
        .collect();
    let residual_tsquery = graph_tsquery(query, &name_words).unwrap_or_default();
    // Facts found only by their wording must also mention a linked name, so
    // "defeat" does not pull in every battle in the book.
    let name_tsquery = if linked.is_empty() {
        String::new()
    } else {
        let names = name_words.iter().cloned().collect::<Vec<_>>().join(" ");
        graph_tsquery(&names, &BTreeSet::new()).unwrap_or_default()
    };
    let full_tsquery = full_tsquery.unwrap_or_default();
    let ids: Vec<i64> = linked.iter().map(|(id, _)| *id).collect();
    let primary: i64 = ids.first().copied().unwrap_or(-1);
    let rows = client
        .query(
            "SELECT f.id, s.name, f.predicate, COALESCE(o.name, f.object_value, ''), f.statement, f.valid_from, f.confidence, \
                    s.entity_type, o.entity_type \
             FROM llmwiki_kg_facts f JOIN llmwiki_kg_entities s ON s.id = f.subject_id \
             LEFT JOIN llmwiki_kg_entities o ON o.id = f.object_id \
             WHERE f.project_key = $1 AND f.invalid_at IS NULL AND ( \
               f.subject_id = ANY($2) OR f.object_id = ANY($2) OR \
               ($6 <> '' AND to_tsvector('simple', f.statement) @@ to_tsquery('simple', $6) \
                AND ($7 = '' OR to_tsvector('simple', f.statement) @@ to_tsquery('simple', $7)))) \
             ORDER BY ( \
               CASE WHEN f.subject_id = $4 OR f.object_id = $4 THEN 2.0 ELSE 0.0 END \
             + CASE WHEN f.subject_id = ANY($2) AND f.object_id = ANY($2) THEN 1.0 ELSE 0.0 END \
             + CASE WHEN $5 <> '' AND to_tsvector('simple', f.statement) @@ to_tsquery('simple', $5) THEN 3.0 ELSE 0.0 END \
             + CASE WHEN $6 <> '' THEN 5.0 * ts_rank(to_tsvector('simple', f.statement), to_tsquery('simple', $6)) ELSE 0.0 END \
             + f.confidence) DESC, f.id \
             LIMIT $3",
            &[&key, &ids, &max_facts, &primary, &residual_tsquery, &full_tsquery, &name_tsquery],
        )
        .await
        .map_err(|err| db_error("fact lookup failed", err))?;
    let mut facts: Vec<(i64, GraphFact)> = rows
        .into_iter()
        .map(|row| {
            (
                row.get(0),
                GraphFact {
                    subject: row.get(1),
                    subject_type: row.get(7),
                    predicate: row.get(2),
                    object: row.get(3),
                    object_type: row.get(8),
                    statement: row.get(4),
                    date: row.get(5),
                    confidence: row.get(6),
                    evidence: Vec::new(),
                    superseded_by: None,
                },
            )
        })
        .collect();
    let fact_ids: Vec<i64> = facts.iter().map(|(id, _)| *id).collect();
    let mut by_fact = load_evidence(client, &fact_ids).await?;
    // Facts known only from superseded document versions rank after current
    // ones and are marked, so an update's values win.
    let versions = crate::commands::doc_versions::project_versions(client, key).await.unwrap_or_default();
    for (id, fact) in facts.iter_mut() {
        fact.evidence = by_fact.remove(id).unwrap_or_default();
        let superseded: Vec<&String> = fact
            .evidence
            .iter()
            .filter_map(|e| versions.get(&e.source_path).and_then(|v| v.superseded_by.as_ref()))
            .collect();
        if !fact.evidence.is_empty() && superseded.len() == fact.evidence.len() {
            fact.superseded_by = superseded.first().map(|s| (*s).clone());
        }
    }
    facts.sort_by_key(|(_, fact)| fact.superseded_by.is_some());
    let mut chunk_scores: BTreeMap<(String, i32), f64> = BTreeMap::new();
    for (rank, (_, fact)) in facts.iter_mut().enumerate() {
        for evidence in &fact.evidence {
            *chunk_scores
                .entry((evidence.source_path.clone(), evidence.chunk_index))
                .or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut chunks: Vec<(String, i32, f64)> =
        chunk_scores.into_iter().map(|((source, index), score)| (source, index, score)).collect();
    chunks.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
    Ok(Some(GraphEvidence {
        entities: linked.into_iter().map(|(_, name)| name).collect(),
        facts: facts.into_iter().map(|(_, fact)| fact).collect(),
        chunks,
    }))
}

async fn load_evidence(client: &Client, fact_ids: &[i64]) -> Result<BTreeMap<i64, Vec<GraphEvidenceRef>>, String> {
    let rows = client
        .query(
            "SELECT e.fact_id, e.source_path, e.chunk_index, c.page_start, e.quote, c.media_path FROM llmwiki_kg_evidence e \
             LEFT JOIN llmwiki_source_chunks c ON c.project_key = e.project_key AND c.source_path = e.source_path \
             AND c.chunk_index = e.chunk_index WHERE e.fact_id = ANY($1) ORDER BY e.source_path, e.chunk_index",
            &[&fact_ids],
        )
        .await
        .map_err(|err| db_error("evidence lookup failed", err))?;
    let mut by_fact: BTreeMap<i64, Vec<GraphEvidenceRef>> = BTreeMap::new();
    for row in rows {
        by_fact.entry(row.get(0)).or_default().push(GraphEvidenceRef {
            source_path: row.get(1),
            chunk_index: row.get(2),
            page: row.get(3),
            quote: row.get(4),
            media_path: row.get(5),
        });
    }
    Ok(by_fact)
}

fn to_agent_fact(fact: &GraphFact) -> crate::agent::types::AgentFact {
    crate::agent::types::AgentFact {
        subject: fact.subject.clone(),
        subject_type: fact.subject_type.clone(),
        predicate: fact.predicate.clone(),
        object: fact.object.clone(),
        object_type: fact.object_type.clone(),
        date: fact.date.clone(),
        statement: match &fact.superseded_by {
            Some(_) => format!("{} (older version)", fact.statement),
            None => fact.statement.clone(),
        },
        evidence: fact
            .evidence
            .iter()
            .take(3)
            .map(|e| crate::agent::types::AgentFactEvidence {
                source_path: e.source_path.clone(),
                chunk_index: e.chunk_index,
                page: e.page,
                quote: e.quote.clone(),
                media_path: e.media_path.clone(),
            })
            .collect(),
    }
}

/// Render linked facts as one compact, cited reference for the prompt.
pub fn facts_reference(evidence: &GraphEvidence) -> Option<AgentReference> {
    if evidence.facts.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    for fact in &evidence.facts {
        let mut line = format!("- {}", fact.statement.trim());
        if let Some(date) = fact.date.as_deref().filter(|d| !d.is_empty()) {
            if !fact.statement.contains(date) {
                line.push_str(&format!(" ({date})"));
            }
        }
        if let Some(first) = fact.evidence.first() {
            let file = std::path::Path::new(&first.source_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&first.source_path);
            let pages = page_label(first.page, first.page).map(|p| format!(", {p}")).unwrap_or_default();
            line.push_str(&format!(" [{file}{pages}]"));
        }
        if let Some(by) = &fact.superseded_by {
            let by = by.rsplit('/').next().unwrap_or(by);
            line.push_str(&format!(" (older version — superseded by {by}; check it for the current value)"));
        }
        lines.push(line);
    }
    Some(AgentReference {
        title: format!("Knowledge graph facts: {}", evidence.entities.join(", ")),
        path: "kg:facts".to_string(),
        kind: "graph".to_string(),
        snippet: Some(trim_text(&lines.join("\n"), MAX_FACT_REFERENCE_CHARS)),
        score: None,
        knowledge_context: Some(crate::agent::types::AgentKnowledgeContext {
            related_to: evidence.entities.clone(),
            tags: Vec::new(),
            outgoing_links: Vec::new(),
            backlinks: Vec::new(),
            link_count: evidence.facts.len(),
            latest_version: None,
            facts: evidence.facts.iter().map(to_agent_fact).collect(),
        }),
    })
}

// ── Neighbourhood (graph views) ─────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeighborhoodNode {
    pub id: i64,
    pub name: String,
    pub entity_type: String,
    pub mentions: i32,
    pub description: String,
    pub focus: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NeighborhoodEdge {
    pub id: i64,
    pub source: i64,
    /// Target entity; `None` for value facts (see `value`).
    pub target: Option<i64>,
    pub value: Option<String>,
    pub predicate: String,
    pub statement: String,
    pub date: Option<String>,
    pub evidence: Vec<GraphEvidenceRef>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Neighborhood {
    pub nodes: Vec<NeighborhoodNode>,
    pub edges: Vec<NeighborhoodEdge>,
}

/// Subgraph for the graph views: facts around the entities a query names (or
/// one entity id), or the most-mentioned entities and the facts among them.
pub async fn neighborhood(
    project_path: &str,
    query: Option<&str>,
    entity_id: Option<i64>,
    limit: i64,
) -> Result<Neighborhood, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let limit = limit.clamp(10, 500);
    let (focus, overview): (Vec<i64>, bool) = match (entity_id, query.map(str::trim).filter(|q| !q.is_empty())) {
        (Some(id), _) => (vec![id], false),
        (None, Some(q)) => (link_entities(&client, &key, q).await?.into_iter().map(|(id, _)| id).collect(), false),
        (None, None) => {
            let rows = client
                .query(
                    "SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 ORDER BY mention_count DESC, id LIMIT 40",
                    &[&key],
                )
                .await
                .map_err(|err| db_error("overview failed", err))?;
            (rows.into_iter().map(|row| row.get(0)).collect(), true)
        }
    };
    if focus.is_empty() {
        return Ok(Neighborhood::default());
    }
    let edge_filter = if overview {
        "f.subject_id = ANY($2) AND f.object_id = ANY($2)"
    } else {
        "(f.subject_id = ANY($2) OR f.object_id = ANY($2))"
    };
    let rows = client
        .query(
            &format!(
                "SELECT f.id, f.subject_id, f.object_id, f.object_value, f.predicate, f.statement, f.valid_from \
                 FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND f.invalid_at IS NULL AND {edge_filter} \
                 ORDER BY f.confidence DESC, f.id LIMIT $3"
            ),
            &[&key, &focus, &limit],
        )
        .await
        .map_err(|err| db_error("neighbourhood facts failed", err))?;
    let mut edges: Vec<NeighborhoodEdge> = rows
        .into_iter()
        .map(|row| NeighborhoodEdge {
            id: row.get(0),
            source: row.get(1),
            target: row.get(2),
            value: row.get(3),
            predicate: row.get(4),
            statement: row.get(5),
            date: row.get(6),
            evidence: Vec::new(),
        })
        .collect();
    let edge_ids: Vec<i64> = edges.iter().map(|e| e.id).collect();
    let mut evidence = load_evidence(&client, &edge_ids).await?;
    for edge in &mut edges {
        edge.evidence = evidence.remove(&edge.id).unwrap_or_default().into_iter().take(3).collect();
    }
    let mut node_ids: BTreeSet<i64> = focus.iter().copied().collect();
    for edge in &edges {
        node_ids.insert(edge.source);
        if let Some(target) = edge.target {
            node_ids.insert(target);
        }
    }
    let node_ids: Vec<i64> = node_ids.into_iter().collect();
    let focus_set: BTreeSet<i64> = if overview { BTreeSet::new() } else { focus.iter().copied().collect() };
    let rows = client
        .query(
            "SELECT id, name, entity_type, mention_count, description FROM llmwiki_kg_entities WHERE id = ANY($1)",
            &[&node_ids],
        )
        .await
        .map_err(|err| db_error("neighbourhood entities failed", err))?;
    let nodes = rows
        .into_iter()
        .map(|row| {
            let id: i64 = row.get(0);
            NeighborhoodNode {
                id,
                name: row.get(1),
                entity_type: row.get(2),
                mentions: row.get(3),
                description: row.get(4),
                focus: focus_set.contains(&id),
            }
        })
        .collect();
    Ok(Neighborhood { nodes, edges })
}

// ── Tauri commands ──────────────────────────────────────────────────────

use crate::panic_guard::run_guarded_async;

#[tauri::command]
pub async fn kg_build(
    app: tauri::AppHandle,
    project_id: String,
    project_path: String,
    force: Option<bool>,
) -> Result<(), String> {
    let llm = crate::api_server::llm_config_for_project(&app, &project_id)
        .ok_or_else(|| "Configure a chat model to build the knowledge graph".to_string())?;
    start_project_build(project_path, llm, crate::api_server::figure_step_for_project(&app, &project_id), force.unwrap_or(false))
}

#[tauri::command]
pub async fn kg_build_source(
    app: tauri::AppHandle,
    project_id: String,
    project_path: String,
    source_path: String,
) -> Result<SourceGraphOutcome, String> {
    run_guarded_async("kg_build_source", async move {
        let llm = crate::api_server::llm_config_for_project(&app, &project_id)
            .ok_or_else(|| "Configure a chat model to build the knowledge graph".to_string())?;
        let figures = crate::api_server::figure_step_for_project(&app, &project_id);
        enrich_source(&project_path, &source_path, &llm, figures.as_ref(), false).await
    })
    .await
}

#[tauri::command]
pub async fn kg_neighborhood(
    project_path: String,
    query: Option<String>,
    entity_id: Option<i64>,
    limit: Option<i64>,
) -> Result<Neighborhood, String> {
    run_guarded_async("kg_neighborhood", async move {
        neighborhood(&project_path, query.as_deref(), entity_id, limit.unwrap_or(150)).await
    })
    .await
}

#[tauri::command]
pub async fn kg_status(project_path: String) -> Result<GraphStatus, String> {
    run_guarded_async("kg_status", async move { Ok(graph_status(&project_path).await) }).await
}

#[tauri::command]
pub async fn kg_remove_source(project_path: String, source_path: String) -> Result<(), String> {
    run_guarded_async("kg_remove_source", async move {
        if crate::commands::source_index::active_config().is_none() {
            return Ok(());
        }
        remove_source_graph(&project_path, &source_path).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fake OpenAI-compatible chat server: returns an extraction for the
    /// chunks in the prompt, based on simple phrase matches.
    fn spawn_fake_llm() -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(request.as_reader(), &mut body);
                let value: Value = serde_json::from_str(&body).unwrap_or_default();
                let prompt = value["messages"]
                    .as_array()
                    .and_then(|m| m.last())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("")
                    .to_string();
                let mut chunk = 0i64;
                let mut entities = Vec::new();
                let mut facts = Vec::new();
                for line in prompt.lines() {
                    if let Some(rest) = line.strip_prefix("[chunk ") {
                        chunk = rest.split(']').next().unwrap_or("0").parse().unwrap_or(0);
                    }
                    if line.contains("Pulakesin II defeated Harshavardhana") {
                        entities.push(serde_json::json!({"name":"Pulakesin II","type":"person","aliases":["Pulakeshin II"],"description":"Greatest Badami Chalukya ruler."}));
                        entities.push(serde_json::json!({"name":"Harshavardhana","type":"person","aliases":["Harsha"]}));
                        facts.push(serde_json::json!({"subject":"Pulakesin II","predicate":"defeated","object":"Harshavardhana","object_is_entity":true,"date":"c. AD 620","statement":"Pulakesin II defeated Harshavardhana on the Narmada.","chunk":chunk,"quote":"Pulakesin II defeated Harshavardhana","confidence":0.9}));
                    }
                    if line.contains("Pulakesin I was the founder") {
                        entities.push(serde_json::json!({"name":"Pulakesin I","type":"person"}));
                        entities.push(serde_json::json!({"name":"Chalukyas of Vatapi","type":"dynasty","aliases":["Badami Chalukyas"]}));
                        facts.push(serde_json::json!({"subject":"Pulakesin I","predicate":"founded","object":"Chalukyas of Vatapi","object_is_entity":true,"statement":"Pulakesin I founded the grandeur of the Chalukyas of Vatapi.","chunk":chunk,"quote":"Pulakesin I was the founder","confidence":0.8}));
                    }
                }
                let content = serde_json::json!({ "entities": entities, "facts": facts }).to_string();
                let response = serde_json::json!({
                    "id": "x", "object": "chat.completion",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }]
                });
                let _ = request.respond(
                    tiny_http::Response::from_string(response.to_string())
                        .with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap()),
                );
            }
        });
        format!("http://{addr}")
    }

    /// Build → search → hybrid search → remove, against a real Postgres.
    /// `LLM_WIKI_TEST_PG_URL=postgres://localhost/llm_wiki cargo test knowledge_graph -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn graph_build_and_retrieval_end_to_end() {
        use crate::commands::source_index::{hybrid_search, set_active_config, SourceIndexConfig, SourceSearchOptions};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = format!("/tmp/llm-wiki-kg-test-{}", uuid::Uuid::new_v4());
        let key = project_key(&project);
        let rel = "raw/sources/history.txt";
        let client = active_client().await.unwrap();
        ensure_schema(&client).await.unwrap();
        let chunks = [
            ("Chalukyas › Pulakesin I", 301, "4.4.1 The Chalukyas of Badami. Pulakesin I was the founder of the majestic grandeur of the Chalukyas of Vatapi."),
            ("Chalukyas › Pulakesin II", 302, "Pulakesin II ruled from AD 608 to 642. Pulakesin II defeated Harshavardhana around AD 620 on the banks of the Narmada."),
            ("Guptas", 80, "Chandragupta II presided over the golden age of the Guptas."),
        ];
        for (i, (heading, page, content)) in chunks.iter().enumerate() {
            client
                .execute(
                    "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, page_start, page_end, content, embedding_model, dims, embedding) \
                     VALUES ($1,$2,$3,$4,$5,$5,$6,'test',3,'[1,0,0]'::text::vector)",
                    &[&key, &rel, &(i as i32), heading, page, content],
                )
                .await
                .unwrap();
        }
        client
            .execute(
                "INSERT INTO llmwiki_source_documents (project_key, source_path, content_hash, embedding_model, dims, chunk_count) VALUES ($1,$2,'h1','test',3,3)",
                &[&key, &rel],
            )
            .await
            .unwrap();

        let llm: LlmConfig = serde_json::from_value(serde_json::json!({
            "provider": "custom", "model": "fake-extractor", "customEndpoint": spawn_fake_llm()
        }))
        .unwrap();
        let outcome = build_source_graph(&project, rel, &llm, false).await.unwrap();
        assert_eq!(outcome.status, "built", "{outcome:?}");
        assert_eq!(outcome.facts, 2, "{outcome:?}");
        assert_eq!(build_source_graph(&project, rel, &llm, false).await.unwrap().status, "unchanged");

        let evidence = graph_evidence(&client, &key, "Who did Pulakesin II defeat?", 30).await.unwrap().unwrap();
        assert_eq!(evidence.entities.first().map(String::as_str), Some("Pulakesin II"), "{:?}", evidence.entities);
        let fact = evidence.facts.iter().find(|f| f.predicate == "defeated").unwrap();
        assert_eq!(fact.object, "Harshavardhana");
        assert_eq!(fact.evidence[0].page, Some(302));
        assert_eq!(evidence.chunks[0].1, 1);
        // Aliases link too, and regnal numbers keep kings apart.
        let alias = graph_evidence(&client, &key, "what did Pulakeshin II do", 30).await.unwrap().unwrap();
        assert_eq!(alias.entities.first().map(String::as_str), Some("Pulakesin II"));
        let founder = graph_evidence(&client, &key, "Pulakesin I", 30).await.unwrap().unwrap();
        assert!(founder.facts.iter().any(|f| f.predicate == "founded"), "{:?}", founder.facts);

        let refs = hybrid_search(&project, "Who did Pulakesin II defeat?", None, &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new() })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refs[0].path, "kg:facts");
        assert!(refs[0].snippet.as_deref().unwrap().contains("defeated Harshavardhana"));
        assert!(refs.iter().any(|r| r.kind == "source" && r.snippet.as_deref().unwrap_or("").contains("Narmada")));

        // Structured facts travel with the reference for the answer graph.
        let facts = &refs[0].knowledge_context.as_ref().unwrap().facts;
        let defeated = facts.iter().find(|f| f.predicate == "defeated").unwrap();
        assert_eq!(defeated.subject_type, "person");
        assert_eq!(defeated.object_type.as_deref(), Some("person"));
        assert_eq!(defeated.evidence[0].page, Some(302));

        // Neighbourhood for the graph view.
        let hood = neighborhood(&project, Some("Pulakesin II"), None, 50).await.unwrap();
        assert!(hood.nodes.iter().any(|n| n.name == "Harshavardhana"), "{:?}", hood.nodes);
        assert!(hood.nodes.iter().any(|n| n.focus && n.name == "Pulakesin II"));
        assert!(hood.edges.iter().any(|e| e.predicate == "defeated" && e.evidence[0].page == Some(302)));
        let overview = neighborhood(&project, None, None, 50).await.unwrap();
        assert!(overview.nodes.len() >= 2);

        // A figure passage is found and returned as an image reference, and
        // adding it updates the graph incrementally.
        client
            .execute(
                "INSERT INTO llmwiki_source_chunks (project_key, source_path, chunk_index, heading_path, page_start, page_end, content, embedding_model, dims, embedding, kind, media_path) \
                 VALUES ($1,$2,$3,'Chalukyas',303,303,'[Figure, p. 303] Fig. 4.1 Map of the Chalukya kingdom showing Vatapi and Kanchi.','test',3,'[0,1,0]'::text::vector,'image','wiki/media/history/img-1.png')",
                &[&key, &rel, &crate::commands::source_images::IMAGE_CHUNK_BASE],
            )
            .await
            .unwrap();
        let figure_refs = hybrid_search(&project, "map of the Chalukya kingdom", None, &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new() })
            .await
            .unwrap()
            .unwrap();
        let figure = figure_refs.iter().find(|r| r.kind == "image").expect("figure reference");
        assert_eq!(figure.path, "wiki/media/history/img-1.png");
        assert!(figure.title.contains("p. 303"), "{}", figure.title);
        let rebuilt = build_source_graph(&project, rel, &llm, false).await.unwrap();
        assert_eq!(rebuilt.status, "figures_added", "{rebuilt:?}");
        assert_eq!(rebuilt.facts, 2, "text facts kept when only figures change");

        let status = graph_status(&project).await;
        assert_eq!(status.facts, 2);
        assert_eq!(status.sources_built, 1);

        remove_source_graph(&project, rel).await.unwrap();
        assert_eq!(graph_status(&project).await.entities, 0);
        client.execute("DELETE FROM llmwiki_source_chunks WHERE project_key = $1", &[&key]).await.unwrap();
        client.execute("DELETE FROM llmwiki_source_documents WHERE project_key = $1", &[&key]).await.unwrap();
        set_active_config(None);
    }

    #[test]
    fn canonical_keys_keep_regnal_numbers_and_drop_articles() {
        assert_eq!(canonical_key("Pulakesin II"), "pulakesin ii");
        assert_ne!(canonical_key("Pulakesin I"), canonical_key("Pulakesin II"));
        assert_eq!(canonical_key("The Mauryan Empire"), "mauryan empire");
        assert_eq!(canonical_key("  Growth-Intelligence  Platform (GIP) "), "growth intelligence platform gip");
        assert_eq!(normalize_predicate("Defeated in battle"), "defeated_in_battle");
        assert_eq!(normalize_type("Dynasty"), "organization");
        assert_eq!(normalize_type("spaceship"), "other");
    }

    #[test]
    fn phonetic_keys_tolerate_transliteration_but_keep_numerals() {
        assert_eq!(phonetic_key("pulakeshin ii"), phonetic_key("pulakesin ii"));
        assert_ne!(phonetic_key("pulakesin i"), phonetic_key("pulakesin ii"));
        assert_eq!(phonetic_key("vaatapi"), phonetic_key("vatapi"));
        assert_eq!(phonetic_key("chalukkya"), "chalukya");
        assert_eq!(phonetic_key("xx"), "xx");
        let none = BTreeSet::new();
        let names: BTreeSet<String> = ["pulakesin".to_string(), "ii".to_string()].into_iter().collect();
        assert_eq!(graph_tsquery("Who did Pulakesin II defeat?", &names).unwrap(), "defea:*");
        assert!(graph_tsquery("Pulakesin II", &names).is_none());
        assert!(!graph_tsquery("Who did Pulakesin II defeat?", &none).unwrap().contains("ii"));
        assert!(is_roman_numeral("iii") && is_roman_numeral("xiv") && is_roman_numeral("ii"));
        assert!(!is_roman_numeral("mild") && !is_roman_numeral("civil") && !is_roman_numeral("iiii") && !is_roman_numeral("lid"));
    }

    #[test]
    fn extraction_parsing_is_lenient_and_validates_chunks() {
        let raw = "Here is the graph:\n```json\n{\"entities\":[{\"name\":\"Pulakesin II\",\"type\":\"person\",\"aliases\":[\"Pulakeshin II\"]},{\"name\":\"  \"}],\
\"facts\":[{\"subject\":\"Pulakesin II\",\"predicate\":\"defeated\",\"object\":\"Harshavardhana\",\"object_is_entity\":true,\"date\":\"c. AD 620\",\"statement\":\"Pulakesin II defeated Harshavardhana.\",\"chunk\":12,\"quote\":\"defeated Harsha\"},\
{\"subject\":\"X\",\"predicate\":\"p\",\"object\":\"Y\",\"statement\":\"bad chunk\",\"chunk\":99}]}\n```";
        let valid: BTreeSet<i32> = [11, 12].into_iter().collect();
        let parsed = parse_extraction(raw, &valid).unwrap();
        assert_eq!(parsed.entities.len(), 1);
        assert_eq!(parsed.facts.len(), 1);
        assert_eq!(parsed.facts[0].chunk, Some(12));
        assert!(parse_extraction("no json here", &valid).is_err());
        // With a single chunk, a missing chunk number defaults to it.
        let single: BTreeSet<i32> = [4].into_iter().collect();
        let parsed = parse_extraction(r#"{"facts":[{"subject":"A","predicate":"owns","object":"B","statement":"A owns B."}]}"#, &single).unwrap();
        assert_eq!(parsed.facts[0].chunk, Some(4));
    }

    #[test]
    fn chunks_are_batched_by_size() {
        let chunk = |i: i32| ChunkText { index: i, heading: String::new(), page: None, content: "x".repeat(2_500) };
        let batches = batch_chunks(&(0..5).map(chunk).collect::<Vec<_>>());
        assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), vec![2, 2, 1]);
        assert!(batch_chunks(&[]).is_empty());
    }

    #[test]
    fn facts_render_as_cited_lines() {
        let evidence = GraphEvidence {
            entities: vec!["Pulakesin II".into()],
            facts: vec![GraphFact {
                subject: "Pulakesin II".into(),
                subject_type: "person".into(),
                predicate: "defeated".into(),
                object: "Harshavardhana".into(),
                object_type: Some("person".into()),
                statement: "Pulakesin II defeated Harshavardhana.".into(),
                date: Some("c. AD 620".into()),
                confidence: 0.9,
                evidence: vec![GraphEvidenceRef { source_path: "raw/sources/History.pdf".into(), chunk_index: 3, page: Some(312), quote: String::new(), media_path: None }],
                superseded_by: None,
            }],
            chunks: Vec::new(),
        };
        let reference = facts_reference(&evidence).unwrap();
        assert_eq!(reference.kind, "graph");
        assert_eq!(
            reference.snippet.unwrap(),
            "- Pulakesin II defeated Harshavardhana. (c. AD 620) [History.pdf, p. 312]"
        );
        assert!(facts_reference(&GraphEvidence::default()).is_none());
    }
}
