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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Client;

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::agent::tools::trim_text;
use crate::agent::types::AgentReference;
use crate::commands::source_index::{
    active_client, build_tsquery, page_label, project_key, sha256_hex, source_rel_for, project_write_lock, project_xact_lock,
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
-- Bi-temporal facts: valid_from/valid_to are the dates the document states;
-- recorded_from/invalid_at are when the graph learned the fact and when its
-- evidence was replaced. Evidence is tied to passage content (chunk_hash),
-- and retired evidence is kept as history.
ALTER TABLE llmwiki_kg_facts ADD COLUMN IF NOT EXISTS recorded_from timestamptz NOT NULL DEFAULT now();
ALTER TABLE llmwiki_kg_evidence ADD COLUMN IF NOT EXISTS chunk_hash text;
ALTER TABLE llmwiki_kg_evidence ADD COLUMN IF NOT EXISTS retired_at timestamptz;
UPDATE llmwiki_kg_evidence e SET chunk_hash = c.content_hash FROM llmwiki_source_chunks c
 WHERE e.chunk_hash IS NULL AND c.project_key = e.project_key AND c.source_path = e.source_path AND c.chunk_index = e.chunk_index;
ALTER TABLE llmwiki_kg_evidence DROP CONSTRAINT IF EXISTS llmwiki_kg_evidence_pkey;
CREATE UNIQUE INDEX IF NOT EXISTS llmwiki_kg_evidence_hash ON llmwiki_kg_evidence (fact_id, source_path, chunk_hash);
CREATE TABLE IF NOT EXISTS llmwiki_kg_chunks_done (
    project_key text        NOT NULL,
    source_path text        NOT NULL,
    chunk_hash  text        NOT NULL,
    model       text        NOT NULL,
    done_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, source_path, chunk_hash)
);
-- Sources built before incremental tracking: every current passage was
-- extracted, so mark them done once.
INSERT INTO llmwiki_kg_chunks_done (project_key, source_path, chunk_hash, model)
SELECT c.project_key, c.source_path, c.content_hash, s.model FROM llmwiki_source_chunks c
JOIN llmwiki_kg_sources s ON s.project_key = c.project_key AND s.source_path = c.source_path
WHERE NOT EXISTS (SELECT 1 FROM llmwiki_kg_chunks_done d WHERE d.project_key = c.project_key AND d.source_path = c.source_path)
ON CONFLICT DO NOTHING;
CREATE TABLE IF NOT EXISTS llmwiki_kg_fields (
    id          bigserial PRIMARY KEY,
    project_key text        NOT NULL,
    name        text        NOT NULL,
    summary     text        NOT NULL DEFAULT '',
    role        text        NOT NULL DEFAULT 'subject',
    position    integer     NOT NULL DEFAULT 0
);
ALTER TABLE llmwiki_kg_fields ADD COLUMN IF NOT EXISTS source_path text NOT NULL DEFAULT '';
CREATE UNIQUE INDEX IF NOT EXISTS llmwiki_kg_fields_name ON llmwiki_kg_fields (project_key, name);
CREATE TABLE IF NOT EXISTS llmwiki_kg_clusters (
    id          bigserial PRIMARY KEY,
    project_key text        NOT NULL,
    field_id    bigint      NOT NULL REFERENCES llmwiki_kg_fields(id) ON DELETE CASCADE,
    name        text        NOT NULL,
    summary     text        NOT NULL DEFAULT '',
    position    integer     NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS llmwiki_kg_clusters_field ON llmwiki_kg_clusters (field_id);
CREATE TABLE IF NOT EXISTS llmwiki_kg_category_place (
    project_key  text   NOT NULL,
    entity_type  text   NOT NULL,
    cluster_id   bigint NOT NULL REFERENCES llmwiki_kg_clusters(id) ON DELETE CASCADE,
    PRIMARY KEY (project_key, entity_type)
);
CREATE TABLE IF NOT EXISTS llmwiki_kg_cluster_member (
    cluster_id bigint NOT NULL REFERENCES llmwiki_kg_clusters(id) ON DELETE CASCADE,
    entity_id  bigint NOT NULL,
    PRIMARY KEY (cluster_id, entity_id)
);
CREATE TABLE IF NOT EXISTS llmwiki_kg_atlas (
    project_key text        PRIMARY KEY,
    named       boolean     NOT NULL DEFAULT false,
    arranged_at timestamptz NOT NULL DEFAULT now()
);
ALTER TABLE llmwiki_kg_atlas ADD COLUMN IF NOT EXISTS map_version integer NOT NULL DEFAULT 1;
-- Structured records (dlt records mode): the entity a synced row stands for,
-- by its connector, table and id, so rows with the same name stay apart and
-- a foreign key finds its row whatever the row is called.
CREATE TABLE IF NOT EXISTS llmwiki_kg_records (
    project_key text   NOT NULL,
    record_key  text   NOT NULL,
    entity_id   bigint NOT NULL REFERENCES llmwiki_kg_entities(id) ON DELETE CASCADE,
    PRIMARY KEY (project_key, record_key)
);
-- Memories about an entity (commands/memory_graph.rs): the memory layer and
-- the graph share entities, so memory search can follow graph links.
CREATE TABLE IF NOT EXISTS llmwiki_kg_memory_links (
    memory_id bigint NOT NULL,
    entity_id bigint NOT NULL REFERENCES llmwiki_kg_entities(id) ON DELETE CASCADE,
    PRIMARY KEY (memory_id, entity_id)
);
CREATE INDEX IF NOT EXISTS llmwiki_kg_memory_links_entity ON llmwiki_kg_memory_links (entity_id);
"#;

pub(crate) async fn ensure_schema(client: &Client) -> Result<(), String> {
    static READY: OnceLock<Mutex<BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    crate::commands::source_index::ensure_once(&client, "knowledge_graph", SCHEMA_SQL)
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
fn graph_words(query: &str, exclude: &BTreeSet<String>) -> Vec<String> {
    crate::agent::tools::source_query_term_list(&query.to_lowercase())
        .into_iter()
        .map(|term| term.literal)
        .filter(|word| word.chars().count() >= 3)
        .filter(|word| !is_roman_numeral(word))
        .filter(|word| !exclude.contains(word) && !exclude.contains(&canonical_key(word)))
        .collect()
}

fn graph_tsquery(query: &str, exclude: &BTreeSet<String>) -> Option<String> {
    build_tsquery(&graph_words(query, exclude).join(" "))
}

/// Facts matched by wording alone (no entity of the question recognised)
/// must share at least two different words with it, so one everyday word
/// ("planning", "trip") cannot pull in facts from an unrelated document.
fn graph_pair_tsquery(query: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    for word in graph_words(query, &BTreeSet::new()) {
        if let Some(term) = build_tsquery(&word) {
            let term = format!("({term})");
            if !terms.contains(&term) {
                terms.push(term);
            }
        }
        if terms.len() == 8 {
            break;
        }
    }
    if terms.len() < 2 {
        return terms.pop();
    }
    let mut pairs = Vec::new();
    for (i, a) in terms.iter().enumerate() {
        for b in &terms[i + 1..] {
            pairs.push(format!("({a} & {b})"));
        }
    }
    Some(pairs.join(" | "))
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

pub(crate) fn normalize_predicate(predicate: &str) -> String {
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
    /// md5 of the passage text (matches the chunk table's content_hash).
    pub hash: String,
    pub heading: String,
    pub page: Option<i32>,
    pub content: String,
}

// ── Project graph model (ontology) ──────────────────────────────────────

/// A project's own graph model, from `ontology.json` at the project root:
///
/// ```json
/// {
///   "entityTypes": [{"name": "customer", "description": "A company that buys from us"}],
///   "relations":   [{"name": "signed", "description": "customer signed contract"}],
///   "instructions": "Treat SKUs as products; record contract values with currency."
/// }
/// ```
///
/// Its entity types join the built-in ones, its relations are the preferred
/// predicates, and its instructions are added to the extraction prompt.
/// Editing it re-extracts passages on the next build.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Ontology {
    pub entity_types: Vec<OntologyTerm>,
    pub relations: Vec<OntologyTerm>,
    pub instructions: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct OntologyTerm {
    pub name: String,
    pub description: String,
    /// A relation that holds one value at a time (CEO, headquarters, price):
    /// a newer dated statement closes the older one; undated disagreements
    /// are listed for review (graph_quality::check_conflicts).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub functional: bool,
}

pub const ONTOLOGY_FILE: &str = "ontology.json";

impl Ontology {
    fn type_names(&self) -> Vec<String> {
        self.entity_types.iter().map(|t| type_token(&t.name)).filter(|t| !t.is_empty()).collect()
    }

    /// Short fingerprint, so a changed model re-extracts passages.
    fn fingerprint(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        sha256_hex(&json)[..10].to_string()
    }
}

/// A project's graph model, if it has a valid `ontology.json`.
pub fn load_ontology(project_path: &str) -> Option<Ontology> {
    let raw = std::fs::read_to_string(std::path::Path::new(project_path).join(ONTOLOGY_FILE)).ok()?;
    match serde_json::from_str::<Ontology>(&raw) {
        Ok(o) if !o.entity_types.is_empty() || !o.relations.is_empty() || !o.instructions.trim().is_empty() => Some(o),
        Ok(_) => None,
        Err(err) => {
            eprintln!("[KnowledgeGraph] {ONTOLOGY_FILE} ignored: {err}");
            None
        }
    }
}

pub(crate) fn type_token(name: &str) -> String {
    name.trim().to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect::<String>().trim_matches('_').chars().take(40).collect()
}

/// An extracted entity type: one of the project's own types, else a
/// built-in type (with synonyms), else "other".
fn resolve_type(raw: &str, custom: &[String]) -> String {
    let token = type_token(raw);
    if custom.contains(&token) {
        token
    } else {
        normalize_type(raw)
    }
}

fn extraction_system(ontology: Option<&Ontology>) -> String {
    let Some(ontology) = ontology else {
        return EXTRACTION_SYSTEM.to_string();
    };
    let mut types: Vec<String> = ontology.type_names();
    for t in ENTITY_TYPES {
        if !types.iter().any(|x| x == t) {
            types.push(t.to_string());
        }
    }
    let mut system = EXTRACTION_SYSTEM.replace(
        "person|organization|place|event|product|project|concept|document|role|other",
        &types.join("|"),
    );
    system.push_str("\nThis project's graph model:");
    for t in &ontology.entity_types {
        if !t.name.trim().is_empty() {
            system.push_str(&format!("\n- entity type {}: {}", type_token(&t.name), t.description.trim()));
        }
    }
    for r in &ontology.relations {
        if !r.name.trim().is_empty() {
            system.push_str(&format!("\n- preferred predicate {}: {}", normalize_predicate(&r.name), r.description.trim()));
        }
    }
    if !ontology.instructions.trim().is_empty() {
        system.push_str(&format!("\nInstructions: {}", ontology.instructions.trim()));
    }
    system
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

async fn extract_batch(client: &LlmClient, title: &str, batch: &[ChunkText], ontology: Option<&Ontology>) -> Result<Extraction, String> {
    let valid: BTreeSet<i32> = batch.iter().map(|c| c.index).collect();
    let prompt = extraction_prompt(title, batch);
    let system = extraction_system(ontology);
    let custom: Vec<String> = ontology.map(|o| o.type_names()).unwrap_or_default();
    let mut last_err = String::new();
    for attempt in 0..2 {
        match client.generate_text(&system, &prompt, &[]).await {
            Ok(raw) => match parse_extraction(&raw, &valid) {
                Ok(mut extraction) => {
                    for entity in &mut extraction.entities {
                        entity.entity_type = resolve_type(&entity.entity_type, &custom);
                    }
                    return Ok(extraction);
                }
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

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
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

// Progress is also written to Postgres, so a status request that reaches
// another server (behind a load balancer) sees the build too. Writes are
// fire-and-forget and ordered by `seq`; the in-process copy answers when the
// database can't.
const PROGRESS_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_kg_build_progress (
    project_key text        PRIMARY KEY,
    progress    jsonb       NOT NULL,
    seq         bigint      NOT NULL,
    updated_at  timestamptz NOT NULL DEFAULT now()
);
"#;
/// A build that hasn't reported for this long died with its server.
const PROGRESS_STALE_MINUTES: i32 = 15;

/// Strictly increasing across restarts: microseconds since the epoch, or one
/// more than the last value when the clock hasn't moved on.
fn progress_seq() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as i64).unwrap_or(0);
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last + 1);
        match LAST.compare_exchange(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

fn update_progress(key: &str, f: impl FnOnce(&mut BuildProgress)) {
    let snapshot = match progress_map().lock() {
        Ok(mut map) => {
            let entry = map.entry(key.to_string()).or_default();
            f(entry);
            entry.clone()
        }
        Err(_) => return,
    };
    let (key, seq) = (key.to_string(), progress_seq());
    let Ok(json) = serde_json::to_string(&snapshot) else { return };
    if crate::commands::source_index::active_config().is_none() {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let saved = async {
            let client = active_client().await?;
            crate::commands::source_index::ensure_once(&client, "kg_build_progress", PROGRESS_SQL).await.map_err(|e| e.to_string())?;
            client
                .execute(
                    "INSERT INTO llmwiki_kg_build_progress (project_key, progress, seq) VALUES ($1, $2::text::jsonb, $3) \
                     ON CONFLICT (project_key) DO UPDATE SET progress = EXCLUDED.progress, seq = EXCLUDED.seq, updated_at = now() \
                     WHERE llmwiki_kg_build_progress.seq < EXCLUDED.seq",
                    &[&key, &json, &seq],
                )
                .await
                .map_err(|e| e.to_string())
        };
        if let Err(err) = saved.await {
            eprintln!("[KnowledgeGraph] build progress not shared: {err}");
        }
    });
}

fn local_progress(key: &str) -> BuildProgress {
    progress_map()
        .lock()
        .ok()
        .and_then(|map| map.get(key).cloned())
        .unwrap_or_else(|| BuildProgress { state: "idle".to_string(), ..BuildProgress::default() })
}

/// A project's graph build progress, whichever server runs it. A "running"
/// build that stopped reporting is shown as interrupted.
async fn progress_for(key: &str) -> BuildProgress {
    let shared = async {
        let client = active_client().await.ok()?;
        crate::commands::source_index::ensure_once(&client, "kg_build_progress", PROGRESS_SQL).await.ok()?;
        let row = client
            .query_opt(
                "SELECT progress::text, updated_at < now() - make_interval(mins => $2) FROM llmwiki_kg_build_progress WHERE project_key = $1",
                &[&key, &PROGRESS_STALE_MINUTES],
            )
            .await
            .ok()??;
        let mut progress: BuildProgress = serde_json::from_str(row.get::<_, &str>(0)).ok()?;
        if progress.state == "running" && row.get::<_, bool>(1) {
            progress.state = "error".to_string();
            progress.errors.push("the build stopped reporting (its server stopped); start it again".to_string());
        }
        Some(progress)
    };
    match shared.await {
        Some(progress) => progress,
        None => local_progress(key),
    }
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
            "SELECT chunk_index, heading_path, page_start, content, content_hash FROM llmwiki_source_chunks \
             WHERE project_key = $1 AND source_path = $2 ORDER BY chunk_index",
            &[&key, &rel],
        )
        .await
        .map_err(|err| format!("load chunks failed: {err}"))?;
    Ok(rows
        .into_iter()
        .map(|row| ChunkText { index: row.get(0), heading: row.get(1), page: row.get(2), content: row.get(3), hash: row.get(4) })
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
    // A synced record's facts come from its columns (`store_record_graph`), never the LLM.
    if let Some(row) = client
        .query_opt("SELECT entities, facts FROM llmwiki_kg_sources WHERE project_key = $1 AND source_path = $2 AND model = $3", &[&key, &rel, &RECORDS_MODEL])
        .await
        .map_err(|err| format!("graph lookup failed: {err}"))?
    {
        return Ok(SourceGraphOutcome { source_path: rel, status: "unchanged".to_string(), entities: row.get::<_, i32>(0) as usize, facts: row.get::<_, i32>(1) as usize, failed_batches: 0 });
    }
    let ontology = load_ontology(project_path);
    // Passages are re-extracted when the model or the project's graph model changes.
    let model = match &ontology {
        Some(o) => format!("{}#{}", llm.model.trim(), o.fingerprint()),
        None => llm.model.trim().to_string(),
    };
    let had_graph = client
        .query_opt("SELECT 1 FROM llmwiki_kg_sources WHERE project_key = $1 AND source_path = $2", &[&key, &rel])
        .await
        .map_err(|err| format!("graph lookup failed: {err}"))?
        .is_some();
    if force {
        clear_source_graph(&client, &key, &rel).await?;
    }
    let chunks = load_chunks(&client, &key, &rel).await?;
    let current_hashes: Vec<String> = chunks.iter().map(|c| c.hash.clone()).collect();
    // Only passages never extracted with this model go to the LLM.
    let done: BTreeSet<String> = client
        .query(
            "SELECT chunk_hash FROM llmwiki_kg_chunks_done WHERE project_key = $1 AND source_path = $2 AND model = $3",
            &[&key, &rel, &model],
        )
        .await
        .map_err(|err| format!("graph progress lookup failed: {err}"))?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let to_extract: Vec<ChunkText> = chunks.iter().filter(|c| !done.contains(&c.hash)).cloned().collect();
    let batches = batch_chunks(&to_extract);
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
    let mut failed = 0usize;
    let mut extractions: Vec<(Extraction, Vec<ChunkText>)> = Vec::new();
    if !batches.is_empty() {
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
                let ontology = ontology.clone();
                async move {
                    let result = extract_batch(&client, &title, &batch, ontology.as_ref()).await;
                    update_progress(&key, |p| p.batches_done += 1);
                    (result, batch)
                }
            })
            .collect();
        let results: Vec<(Result<Extraction, String>, Vec<ChunkText>)> =
            stream::iter(tasks).buffer_unordered(EXTRACTION_CONCURRENCY).collect().await;
        failed = results.iter().filter(|(r, _)| r.is_err()).count();
        if failed * 2 > batch_count {
            let first = results.iter().find_map(|(r, _)| r.as_ref().err().cloned()).unwrap_or_default();
            return Err(format!("{failed} of {batch_count} extraction batches failed: {first}"));
        }
        extractions = results.into_iter().filter_map(|(r, batch)| r.ok().map(|e| (e, batch))).collect();
    }
    let (entities, facts) =
        store_extractions(&client, &key, &rel, &extractions, &current_hashes, &model).await?;
    client
        .execute(
            "INSERT INTO llmwiki_kg_sources (project_key, source_path, content_hash, model, entities, facts, built_at) \
             VALUES ($1,$2,$3,$4,$5,$6,now()) ON CONFLICT (project_key, source_path) DO UPDATE SET \
             content_hash = EXCLUDED.content_hash, model = EXCLUDED.model, entities = EXCLUDED.entities, \
             facts = EXCLUDED.facts, built_at = now()",
            &[&key, &rel, &content_hash, &model, &(entities as i32), &(facts as i32)],
        )
        .await
        .map_err(|err| format!("record graph build failed: {err}"))?;
    // One-value relations that now disagree: the newer dated one wins.
    if let Err(err) = crate::commands::graph_quality::check_conflicts(project_path).await {
        eprintln!("[KnowledgeGraph] conflict check failed: {err}");
    }
    let status = if !had_graph || force {
        "built"
    } else if to_extract.is_empty() {
        "unchanged"
    } else {
        "updated"
    };
    Ok(SourceGraphOutcome { source_path: rel, status: status.to_string(), entities, facts, failed_batches: failed })
}

/// Remove a source's evidence, extraction markers, and facts/entities that
/// nothing else supports (forced rebuilds and source deletion).
async fn clear_source_graph(client: &Client, key: &str, rel: &str) -> Result<(), String> {
    clear_sources_graph(client, key, &[rel.to_string()]).await
}

async fn clear_sources_graph(client: &Client, key: &str, rels: &[String]) -> Result<(), String> {
    let db = |err: tokio_postgres::Error| db_error("graph clear failed", err);
    let _guard = project_write_lock(&key).await;
    let removed = client
        .execute("DELETE FROM llmwiki_kg_evidence WHERE project_key = $1 AND source_path = ANY($2)", &[&key, &rels])
        .await
        .map_err(db)?;
    client
        .execute("DELETE FROM llmwiki_kg_chunks_done WHERE project_key = $1 AND source_path = ANY($2)", &[&key, &rels])
        .await
        .map_err(db)?;
    // The orphan sweeps scan the project's graph; nothing removed, nothing orphaned.
    if removed == 0 {
        return Ok(());
    }
    client
        .execute(
            "DELETE FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_evidence e WHERE e.fact_id = f.id)",
            &[&key],
        )
        .await
        .map_err(db)?;
    client
        .execute(
            "DELETE FROM llmwiki_kg_entities n WHERE n.project_key = $1 AND NOT EXISTS \
             (SELECT 1 FROM llmwiki_kg_facts f WHERE f.subject_id = n.id OR f.object_id = n.id) \
             AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_memory_links l WHERE l.entity_id = n.id)",
            &[&key],
        )
        .await
        .map_err(db)?;
    Ok(())
}

/// Replace this source's contribution to the graph with new extractions,
/// inside one transaction. Entities are shared across sources and merged by
/// canonical name or alias; facts are deduplicated by subject, predicate and
/// object; orphaned facts and entities are removed.
pub(crate) async fn store_extractions(
    client: &Client,
    key: &str,
    rel: &str,
    extractions: &[(Extraction, Vec<ChunkText>)],
    current_hashes: &[String],
    model: &str,
) -> Result<(usize, usize), String> {
    let _guard = project_write_lock(&key).await;
    client.batch_execute("BEGIN").await.map_err(|err| format!("graph transaction failed: {err}"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result = store_extractions_inner(client, key, rel, extractions, current_hashes, model, &[], &HashMap::new()).await;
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
    extractions: &[(Extraction, Vec<ChunkText>)],
    current_hashes: &[String],
    model: &str,
    acl: &[String],
    // Entities already resolved, by canonical key of the name facts use
    // (records mode resolves rows by id, not by name).
    seed: &HashMap<String, i64>,
) -> Result<(usize, usize), String> {
    let acl: Vec<String> = acl.to_vec();
    let acl = acl.as_slice();
    let db = |err: tokio_postgres::Error| db_error("graph write failed", err);
    let mut ids: HashMap<String, i64> = seed.clone();
    let mut touched_entities: BTreeSet<i64> = BTreeSet::new();
    for (extraction, _) in extractions {
        for entity in &extraction.entities {
            let id = upsert_entity(client, key, entity, acl).await?;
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
    for (extraction, batch) in extractions {
        let hash_of: HashMap<i32, &str> = batch.iter().map(|c| (c.index, c.hash.as_str())).collect();
        for fact in &extraction.facts {
            let subject_key = canonical_key(&fact.subject);
            let subject_id = match ids.get(&subject_key) {
                Some(id) => *id,
                None => {
                    let id = upsert_entity(
                        client,
                        key,
                        &ExtractedEntity { name: fact.subject.clone(), entity_type: "other".into(), ..Default::default() },
                        acl,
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
                            acl,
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
                    &format!(
                        "INSERT INTO llmwiki_kg_facts (tenant_id, project_key, fact_key, subject_id, predicate, object_id, \
                         object_value, statement, valid_from, confidence, acl) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) \
                         ON CONFLICT (project_key, fact_key) DO UPDATE SET confidence = GREATEST(llmwiki_kg_facts.confidence, EXCLUDED.confidence), \
                         valid_from = COALESCE(llmwiki_kg_facts.valid_from, EXCLUDED.valid_from), invalid_at = NULL, acl = {} RETURNING id",
                        MERGE_ACL.replace("acl", "llmwiki_kg_facts.acl").replace("$ACL", "$11")
                    ),
                    &[&DEFAULT_TENANT, &key, &fact_key, &subject_id, &predicate, &object_id, &object_value, &statement, &date, &confidence, &acl],
                )
                .await
                .map_err(db)?;
            let fact_id: i64 = row.get(0);
            fact_ids.insert(fact_id);
            let chunk = fact.chunk.unwrap_or(0) as i32;
            let Some(chunk_hash) = hash_of.get(&chunk).copied() else {
                continue;
            };
            client
                .execute(
                    "INSERT INTO llmwiki_kg_evidence (fact_id, project_key, source_path, chunk_index, quote, chunk_hash) \
                     VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (fact_id, source_path, chunk_hash) \
                     DO UPDATE SET retired_at = NULL, chunk_index = EXCLUDED.chunk_index",
                    &[&fact_id, &key, &rel, &chunk, &trim_text(fact.quote.trim(), 300), &chunk_hash],
                )
                .await
                .map_err(db)?;
            touched_entities.insert(subject_id);
            if let Some(id) = object_id {
                touched_entities.insert(id);
            }
        }
    }
    // Mark extracted passages done (successful batches only).
    for (_, batch) in extractions {
        let hashes: Vec<String> = batch.iter().map(|c| c.hash.clone()).collect();
        client
            .execute(
                "INSERT INTO llmwiki_kg_chunks_done (project_key, source_path, chunk_hash, model) \
                 SELECT $1, $2, h, $4 FROM unnest($3::text[]) h ON CONFLICT (project_key, source_path, chunk_hash) DO UPDATE SET model = EXCLUDED.model",
                &[&key, &rel, &hashes, &model],
            )
            .await
            .map_err(db)?;
    }
    // History, not deletion: evidence from passages no longer current is
    // retired, and evidence whose passage came back is reactivated; facts
    // with no active evidence are closed (invalid_at), and reopened when
    // evidence returns.
    let current: Vec<String> = current_hashes.to_vec();
    client
        .execute(
            "UPDATE llmwiki_kg_evidence SET retired_at = now() WHERE project_key = $1 AND source_path = $2 \
             AND retired_at IS NULL AND chunk_hash IS NOT NULL AND NOT (chunk_hash = ANY($3))",
            &[&key, &rel, &current],
        )
        .await
        .map_err(db)?;
    client
        .execute(
            "UPDATE llmwiki_kg_evidence SET retired_at = NULL WHERE project_key = $1 AND source_path = $2 \
             AND retired_at IS NOT NULL AND chunk_hash = ANY($3)",
            &[&key, &rel, &current],
        )
        .await
        .map_err(db)?;
    client
        .execute(
            "UPDATE llmwiki_kg_facts f SET invalid_at = now() WHERE f.project_key = $1 AND f.invalid_at IS NULL \
             AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_evidence e WHERE e.fact_id = f.id AND e.retired_at IS NULL)",
            &[&key],
        )
        .await
        .map_err(db)?;
    client
        .execute(
            "UPDATE llmwiki_kg_facts f SET invalid_at = NULL WHERE f.project_key = $1 AND f.invalid_at IS NOT NULL \
             AND EXISTS (SELECT 1 FROM llmwiki_kg_evidence e WHERE e.fact_id = f.id AND e.retired_at IS NULL)",
            &[&key],
        )
        .await
        .map_err(db)?;
    let live_entities = client
        .query_one(
            "SELECT count(DISTINCT n.id) FROM llmwiki_kg_entities n JOIN llmwiki_kg_facts f \
             ON (f.subject_id = n.id OR f.object_id = n.id) JOIN llmwiki_kg_evidence e ON e.fact_id = f.id \
             WHERE n.project_key = $1 AND e.source_path = $2 AND e.retired_at IS NULL AND f.invalid_at IS NULL",
            &[&key, &rel],
        )
        .await
        .map_err(db)?
        .get::<_, i64>(0);
    let _ = fact_ids;
    let source_facts = client
        .query_one(
            "SELECT count(DISTINCT fact_id) FROM llmwiki_kg_evidence WHERE project_key = $1 AND source_path = $2 AND retired_at IS NULL",
            &[&key, &rel],
        )
        .await
        .map_err(db)?
        .get::<_, i64>(0);
    Ok((live_entities as usize, source_facts as usize))
}

/// Learn graph facts from what a person said in a chat: entities and
/// relations are extracted from their message as from a document passage,
/// with evidence pointing at the conversation
/// (`conversations/<session id>`). On the hosted server the facts are
/// private to that person (`viewer`); on the desktop (no viewer) they are
/// the project's. Returns the number of facts recorded.
pub async fn learn_from_conversation(
    project_path: &str,
    viewer: &str,
    session_id: &str,
    text: &str,
    llm: &crate::agent::provider::LlmConfig,
) -> Result<usize, String> {
    let text = text.trim();
    if text.chars().count() < 20 || session_id.trim().is_empty() {
        return Ok(0);
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    // Every project learns, with or without a graph built from documents:
    // a chat-only project (personal memory) gets its graph from what is said.
    let rel = format!("conversations/{}", session_id.trim());
    let hash = crate::commands::source_index::md5_hex(text);
    // Turns of the same conversation keep their evidence: they are all
    // "current" for this source.
    let mut current: Vec<String> = client
        .query(
            "SELECT DISTINCT chunk_hash FROM llmwiki_kg_evidence WHERE project_key = $1 AND source_path = $2 AND chunk_hash IS NOT NULL",
            &[&key, &rel],
        )
        .await
        .map_err(|err| db_error("conversation evidence lookup failed", err))?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    if current.contains(&hash) {
        return Ok(0);
    }
    current.push(hash.clone());
    let index = current.len() as i32;
    let chunk = ChunkText { index, hash, heading: "Conversation".to_string(), page: None, content: text.to_string() };
    let llm_client = LlmClient::new(llm.clone())?;
    let ontology = load_ontology(project_path);
    let extraction = extract_batch(&llm_client, "Conversation with the user", std::slice::from_ref(&chunk), ontology.as_ref()).await?;
    if extraction.facts.is_empty() {
        return Ok(0);
    }
    let acl: Vec<String> = if viewer.trim().is_empty() { Vec::new() } else { vec![viewer.trim().to_string()] };
    let (_, facts) = store_extractions_inner(&client, &key, &rel, &[(extraction, vec![chunk])], &current, &llm.model, &acl, &HashMap::new()).await?;
    Ok(facts)
}

/// Access list merge: shared (empty) wins over private; private lists join.
const MERGE_ACL: &str = "CASE WHEN cardinality(acl) = 0 OR cardinality($ACL::text[]) = 0 THEN '{}'::text[] \
     ELSE ARRAY(SELECT DISTINCT unnest(acl || $ACL::text[])) END";

async fn upsert_entity(client: &Client, key: &str, entity: &ExtractedEntity, acl: &[String]) -> Result<i64, String> {
    let canonical = canonical_key(&entity.name);
    let aliases: Vec<String> = entity
        .aliases
        .iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty() && canonical_key(a) != canonical)
        .take(10)
        .collect();
    let alias_keys: Vec<String> = aliases.iter().map(|a| canonical_key(a)).collect();
    // Types were resolved at extraction (project types kept); others normalise.
    let entity_type = {
        let token = type_token(&entity.entity_type);
        if token.is_empty() || token == "other" { normalize_type(&entity.entity_type) } else if ENTITY_TYPES.contains(&token.as_str()) { token } else if normalize_type(&token) != "other" { normalize_type(&token) } else { token }
    };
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
                &format!(
                    "UPDATE llmwiki_kg_entities SET \
                     aliases = ARRAY(SELECT DISTINCT unnest(aliases || $2::text[])), \
                     alias_keys = ARRAY(SELECT DISTINCT unnest(alias_keys || $3::text[])), \
                     description = CASE WHEN description = '' THEN $4 ELSE description END, \
                     entity_type = CASE WHEN entity_type = 'other' THEN $5 ELSE entity_type END, \
                     acl = {}, mention_count = mention_count + 1, updated_at = now() WHERE id = $1",
                    MERGE_ACL.replace("$ACL", "$6")
                ),
                &[&id, &aliases, &alias_keys, &description, &entity_type, &acl],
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
            "INSERT INTO llmwiki_kg_entities (tenant_id, project_key, canonical_key, name, entity_type, aliases, alias_keys, description, search_text, mention_count, acl) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,1,$10) RETURNING id",
            &[&DEFAULT_TENANT, &key, &canonical, &entity.name.trim(), &entity_type, &aliases, &alias_keys, &description, &format!("{} {}", entity.name.trim(), aliases.join(" ")), &acl],
        )
        .await
        .map_err(|err| format!("entity insert failed: {err}"))?;
    Ok(row.get(0))
}

// ── Structured records (dlt records mode) ───────────────────────────────

/// The `model` recorded for sources whose graph is written from columns.
pub const RECORDS_MODEL: &str = "records";

/// One synced row, as graph facts: the row is an entity (found again by
/// `key`, its connector, table and id), each column a fact about it, and each
/// foreign key a relation to the entity of the row it points at.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordGraph {
    pub key: String,
    pub name: String,
    pub entity_type: String,
    pub description: String,
    /// "{connector}/{table}", stated as a fact so every row has one.
    pub listed_in: String,
    /// The table's own entity (`listed_in` links to it): what structured
    /// data exists, its columns and keys. Its key and description.
    pub table_key: String,
    pub table_description: String,
    /// (column, value)
    pub attributes: Vec<(String, String)>,
    pub relations: Vec<RecordLink>,
    /// Columns whose value is a thing of its own (country, status, team):
    /// linked to one shared entity per value, so rows meet there.
    pub values: Vec<RecordValue>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordValue {
    pub column: String,
    pub value: String,
    /// "country" for column "country": entities of compatible types join.
    pub entity_type: String,
}

impl RecordValue {
    /// One entity per (type, value) across tables and connectors.
    pub fn key(&self) -> String {
        format!("value {} {}", type_token(&self.entity_type), canonical_key(&self.value))
    }
}

/// Entity types that may be the same thing (a `customer` row and an
/// `organization` from documents); anything joins `other`.
const TYPE_FAMILIES: &[&[&str]] = &[
    &["organization", "company", "customer", "client", "vendor", "supplier", "account", "partner", "employer", "brand", "team", "department"],
    &["person", "employee", "user", "contact", "member", "customer", "author", "owner", "manager", "staff", "lead"],
    &["place", "country", "city", "location", "region", "state", "site", "office", "address"],
    &["product", "item", "sku", "service", "plan", "tool", "software"],
    &["project", "initiative", "program", "programme"],
    &["event", "meeting", "incident", "order", "purchase", "transaction"],
    &["document", "file", "report", "contract", "policy", "page"],
];

pub(crate) fn types_compatible(a: &str, b: &str) -> bool {
    let (a, b) = (type_token(a), type_token(b));
    if a == b || a.is_empty() || b.is_empty() || a == "other" || b == "other" {
        return true;
    }
    let (sa, sb) = (crate::commands::source_sync::singular(&a), crate::commands::source_sync::singular(&b));
    sa == sb || TYPE_FAMILIES.iter().any(|f| f.contains(&sa.as_str()) && f.contains(&sb.as_str()))
}

/// A cell that is a date ("2024-03-01", "2024-03-01T10:00:00Z", "1 March
/// 2024"), as YYYY-MM-DD: it dates the fact (temporal questions).
pub(crate) fn cell_date(value: &str) -> Option<String> {
    let v = value.trim();
    if v.len() < 8 || v.len() > 40 || !v.chars().any(|c| c.is_ascii_digit()) || v.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-') && !v.contains('-') {
        return None;
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d") {
        return Some(d.to_string());
    }
    crate::commands::memory::parse_when(v).map(|t| t.date_naive().to_string())
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordLink {
    pub predicate: String,
    /// The target row's key.
    pub key: String,
    /// Its name until that row is synced ("customer 42").
    pub placeholder: String,
    pub entity_type: String,
}

/// The facts of a record, citing the passage each value appears in.
fn record_extraction(record: &RecordGraph, chunks: &[ChunkText], names: &HashMap<String, String>) -> Extraction {
    let cite = |needle: &str| -> i64 {
        chunks.iter().find(|c| !needle.is_empty() && c.content.contains(needle)).or(chunks.first()).map(|c| c.index as i64).unwrap_or(0)
    };
    let fact = |predicate: &str, object: &str, is_entity: bool, statement: String, needle: &str| ExtractedFact {
        subject: record.key.clone(),
        predicate: predicate.to_string(),
        object: object.to_string(),
        object_is_entity: Some(is_entity),
        statement,
        chunk: Some(cite(needle)),
        quote: trim_text(needle, 300),
        confidence: Some(1.0),
        ..Default::default()
    };
    let mut facts = Vec::new();
    if record.table_key.is_empty() {
        facts.push(fact("listed_in", &record.listed_in, false, format!("{} is a {} record in {}", record.name, record.entity_type, record.listed_in), &record.name));
    } else {
        facts.push(fact("listed_in", &record.table_key, true, format!("{} is a {} record in {}", record.name, record.entity_type, record.listed_in), &record.name));
    }
    for (column, value) in &record.attributes {
        let mut f = fact(column, value, false, format!("{} — {}: {}", record.name, column.replace('_', " "), value), value);
        if let Some(date) = cell_date(value) {
            f.date = date;
        }
        facts.push(f);
    }
    for v in &record.values {
        facts.push(fact(&v.column, &v.key(), true, format!("{} — {}: {}", record.name, v.column.replace('_', " "), v.value), &v.value));
    }
    for link in &record.relations {
        let target = names.get(&link.key).unwrap_or(&link.placeholder);
        facts.push(fact(&link.predicate, &link.key, true, format!("{} — {}: {}", record.name, link.predicate.replace('_', " "), target), &link.placeholder));
    }
    Extraction { entities: Vec::new(), facts }
}

async fn insert_record_entity(client: &Client, key: &str, name: &str, entity_type: &str, description: &str, fallback: &str) -> Result<i64, String> {
    for candidate in [name.trim().to_string(), format!("{} ({fallback})", name.trim())] {
        let canonical = canonical_key(&candidate);
        if canonical.is_empty() {
            continue;
        }
        let row = client
            .query_opt(
                "INSERT INTO llmwiki_kg_entities (tenant_id, project_key, canonical_key, name, entity_type, description, search_text, mention_count) \
                 VALUES ($1,$2,$3,$4,$5,$6,$4,1) ON CONFLICT (project_key, canonical_key) DO NOTHING RETURNING id",
                &[&DEFAULT_TENANT, &key, &canonical, &candidate, &entity_type, &trim_text(description, 400)],
            )
            .await
            .map_err(|err| db_error("record entity insert failed", err))?;
        if let Some(row) = row {
            return Ok(row.get(0));
        }
    }
    Err(format!("no free name for record entity {name}"))
}

/// The entity for a row: the one it had, else a document entity of the same
/// name that no other row claims (so records join what documents say), else
/// a new one. `name` is None for a row only pointed at so far.
async fn resolve_record_entity(
    client: &Client,
    key: &str,
    record_key: &str,
    name: Option<&str>,
    placeholder: &str,
    entity_type: &str,
    description: &str,
    own: bool,
) -> Result<i64, String> {
    let db = |err: tokio_postgres::Error| db_error("record entity failed", err);
    let entity_type = type_token(entity_type);
    let entity_type = if entity_type.is_empty() { "other".to_string() } else { entity_type };
    let known: Option<i64> = client
        .query_opt("SELECT entity_id FROM llmwiki_kg_records WHERE project_key = $1 AND record_key = $2", &[&key, &record_key])
        .await
        .map_err(db)?
        .map(|row| row.get(0));
    if let Some(id) = known {
        if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
            let canonical = canonical_key(name);
            let previous: String = client
                .query_one("SELECT name FROM llmwiki_kg_entities WHERE id = $1", &[&id])
                .await
                .map_err(db)?
                .get(0);
            // Renamed upstream: take the new name unless another entity has it.
            let taken = client
                .query_opt("SELECT 1 FROM llmwiki_kg_entities WHERE project_key = $1 AND canonical_key = $2 AND id <> $3", &[&key, &canonical, &id])
                .await
                .map_err(db)?
                .is_some();
            if !taken && !canonical.is_empty() {
                client
                    .execute(
                        "UPDATE llmwiki_kg_entities SET name = $2, canonical_key = $3, \
                         entity_type = CASE WHEN entity_type = 'other' THEN $4 ELSE entity_type END, \
                         description = CASE WHEN $5 = '' THEN description WHEN description = '' OR description LIKE '% record % in %' OR description LIKE 'Table %' THEN $5 ELSE description END, \
                         search_text = $2 || ' ' || array_to_string(aliases, ' '), updated_at = now() WHERE id = $1",
                        &[&id, &name, &canonical, &entity_type, &trim_text(description, 400)],
                    )
                    .await
                    .map_err(db)?;
                // Rows that point at it said its old name (or its placeholder).
                if previous != name {
                    client
                        .execute(
                            "UPDATE llmwiki_kg_facts SET statement = replace(statement, ': ' || $3, ': ' || $4) WHERE project_key = $1 AND object_id = $2",
                            &[&key, &id, &previous, &name],
                        )
                        .await
                        .map_err(db)?;
                }
            } else {
                client
                    .execute(
                        "UPDATE llmwiki_kg_entities SET entity_type = CASE WHEN entity_type = 'other' THEN $2 ELSE entity_type END, \
                         description = CASE WHEN $3 = '' THEN description WHEN description = '' OR description LIKE '% record % in %' OR description LIKE 'Table %' THEN $3 ELSE description END, updated_at = now() WHERE id = $1",
                        &[&id, &entity_type, &trim_text(description, 400)],
                    )
                    .await
                    .map_err(db)?;
            }
        }
        // The row's own sync says what it is: a new mapping (an approved
        // ontology, an edited connector) retypes it. Rows that only point at
        // it name a placeholder type and leave it alone.
        if own && entity_type != "other" {
            client
                .execute("UPDATE llmwiki_kg_entities SET entity_type = $2, updated_at = now() WHERE id = $1 AND entity_type <> $2", &[&id, &entity_type])
                .await
                .map_err(db)?;
        }
        return Ok(id);
    }
    let id = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => {
            // A document entity of the same name that no row claims, and of a
            // type that can be the same thing (a customer row must not join a place).
            let shared = client
                .query_opt(
                    "SELECT n.id, n.entity_type FROM llmwiki_kg_entities n WHERE n.project_key = $1 AND n.canonical_key = $2 AND cardinality(n.acl) = 0 \
                     AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_records r WHERE r.project_key = $1 AND r.entity_id = n.id)",
                    &[&key, &canonical_key(name)],
                )
                .await
                .map_err(db)?
                .filter(|row| types_compatible(&row.get::<_, String>(1), &entity_type));
            match shared {
                Some(row) => {
                    let id: i64 = row.get(0);
                    client
                        .execute(
                            "UPDATE llmwiki_kg_entities SET entity_type = CASE WHEN entity_type = 'other' THEN $2 ELSE entity_type END, \
                             description = CASE WHEN description = '' THEN $3 ELSE description END, updated_at = now() WHERE id = $1",
                            &[&id, &entity_type, &trim_text(description, 400)],
                        )
                        .await
                        .map_err(db)?;
                    id
                }
                None => insert_record_entity(client, key, name, &entity_type, description, placeholder).await?,
            }
        }
        None => insert_record_entity(client, key, placeholder, &entity_type, description, record_key).await?,
    };
    client
        .execute(
            "INSERT INTO llmwiki_kg_records (project_key, record_key, entity_id) VALUES ($1,$2,$3) ON CONFLICT (project_key, record_key) DO UPDATE SET entity_id = EXCLUDED.entity_id",
            &[&key, &record_key, &id],
        )
        .await
        .map_err(db)?;
    Ok(id)
}

/// Set the description of the entity a record key stands for (a synced
/// table's entity follows its row count), if it exists.
pub async fn describe_record_entity(project_path: &str, record_key: &str, description: &str) -> Result<(), String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    client
        .execute(
            "UPDATE llmwiki_kg_entities n SET description = $3, updated_at = now() FROM llmwiki_kg_records r \
             WHERE r.project_key = $1 AND r.record_key = $2 AND n.id = r.entity_id AND n.description IS DISTINCT FROM $3",
            &[&key, &record_key, &trim_text(description, 400)],
        )
        .await
        .map_err(|err| db_error("record description failed", err))?;
    Ok(())
}

/// Write a synced row's graph facts from its columns (no LLM). `source_path`
/// is the row's file; its passages are cut as the passage index cuts them,
/// so evidence points at the same passages. Re-sending a changed row closes
/// the facts it no longer states, as for documents. Returns (entities, facts).
pub async fn store_record_graph(project_path: &str, source_path: &str, record: &RecordGraph) -> Result<(usize, usize), String> {
    let rel = source_rel_for(project_path, source_path)?;
    let key = project_key(project_path);
    let abs = std::path::Path::new(project_path).join(&rel);
    let text = crate::agent::tools::read_source_text(&abs).ok_or_else(|| format!("{rel} could not be read"))?;
    let chunks: Vec<ChunkText> = crate::commands::source_index::chunk_source_text(&text)
        .into_iter()
        .map(|c| ChunkText {
            index: c.index as i32,
            hash: crate::commands::source_index::md5_hex(&c.content.replace('\0', "")),
            heading: c.heading_path,
            page: c.page_start,
            content: c.content,
        })
        .collect();
    if chunks.is_empty() {
        return Err(format!("{rel} is empty"));
    }
    let hashes: Vec<String> = chunks.iter().map(|c| c.hash.clone()).collect();
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let _guard = project_write_lock(&key).await;
    client.batch_execute("BEGIN").await.map_err(|err| format!("graph transaction failed: {err}"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result = async {
        let mut seed: HashMap<String, i64> = HashMap::new();
        let mut names: HashMap<String, String> = HashMap::new();
        let id = resolve_record_entity(&client, &key, &record.key, Some(&record.name), &record.key, &record.entity_type, &record.description, true).await?;
        seed.insert(canonical_key(&record.key), id);
        if !record.table_key.is_empty() {
            let table = resolve_record_entity(&client, &key, &record.table_key, Some(&format!("{} table", record.listed_in)), &record.listed_in, "dataset_table", &record.table_description, false).await?;
            seed.insert(canonical_key(&record.table_key), table);
        }
        for v in &record.values {
            let value = resolve_record_entity(&client, &key, &v.key(), Some(&v.value), &v.value, &v.entity_type, "", false).await?;
            seed.insert(canonical_key(&v.key()), value);
        }
        for link in &record.relations {
            let target = resolve_record_entity(&client, &key, &link.key, None, &link.placeholder, &link.entity_type, "", false).await?;
            seed.insert(canonical_key(&link.key), target);
            if let Some(row) = client.query_opt("SELECT name FROM llmwiki_kg_entities WHERE id = $1", &[&target]).await.map_err(|err| db_error("record target failed", err))? {
                names.insert(link.key.clone(), row.get(0));
            }
        }
        let extraction = record_extraction(record, &chunks, &names);
        let counts = store_extractions_inner(&client, &key, &rel, &[(extraction, chunks.clone())], &hashes, RECORDS_MODEL, &[], &seed).await?;
        client
            .execute(
                "INSERT INTO llmwiki_kg_sources (project_key, source_path, content_hash, model, entities, facts, built_at) \
                 VALUES ($1,$2,$3,$4,$5,$6,now()) ON CONFLICT (project_key, source_path) DO UPDATE SET \
                 content_hash = EXCLUDED.content_hash, model = EXCLUDED.model, entities = EXCLUDED.entities, facts = EXCLUDED.facts, built_at = now()",
                &[&key, &rel, &sha256_hex(&text), &RECORDS_MODEL, &(counts.0 as i32), &(counts.1 as i32)],
            )
            .await
            .map_err(|err| db_error("record graph source failed", err))?;
        Ok::<_, String>(counts)
    }
    .await;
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

/// Remove a deleted source's evidence, and any facts and entities it alone
/// supported.
pub async fn remove_source_graph(project_path: &str, source_path: &str) -> Result<(), String> {
    remove_sources_graph(project_path, &[source_path.to_string()]).await
}

/// `remove_source_graph` for many sources at once: one sweep for orphaned
/// facts and entities instead of one per source (each sweep scans the
/// project's graph, so removing thousands of rows one by one took hours).
pub async fn remove_sources_graph(project_path: &str, source_paths: &[String]) -> Result<(), String> {
    if source_paths.is_empty() {
        return Ok(());
    }
    let rels = source_paths.iter().map(|p| source_rel_for(project_path, p)).collect::<Result<Vec<_>, _>>()?;
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    clear_sources_graph(&client, &key, &rels).await?;
    client
        .execute("DELETE FROM llmwiki_kg_sources WHERE project_key = $1 AND source_path = ANY($2)", &[&key, &rels])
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
    // This server's own builds (synchronous here); writes from builds on two
    // servers are still serialised by the project write lock.
    if local_progress(&key).state == "running" {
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
                    "SELECT source_path FROM llmwiki_source_documents \
                     WHERE project_key = $1 AND document_type = 'source' ORDER BY source_path",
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
    let mut status = GraphStatus { progress: progress_for(&key).await, ..GraphStatus::default() };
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
    /// When a newer statement of a one-value relation replaced it
    /// (graph_quality::check_conflicts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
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
    /// The passage was replaced by a later revision (history).
    #[serde(default)]
    pub retired: bool,
    /// Section heading of the evidence passage.
    #[serde(default)]
    pub heading: String,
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

/// Everyday words that a short name or alias must never link through
/// ("Off" is a brake setting, "US" a country, "can" in a question is not Canada).
const LINK_STOPWORDS: &[&str] = &[
    "a", "an", "the", "of", "off", "in", "on", "to", "at", "by", "as", "or", "and", "for", "is", "it", "its", "be", "we", "he",
    "she", "do", "so", "no", "up", "if", "me", "my", "us", "am", "are", "was", "his", "her", "him", "one", "two", "not", "but",
    "can", "had", "has", "who", "how", "why", "new", "low", "high", "see", "use", "set", "may", "all", "any", "our", "out",
    "get", "got", "did", "per", "via", "own", "men", "man", "air", "car", "map", "fee", "pin", "jan", "key", "age", "war",
];

/// Names this short are acronyms or codes; they link only when the question
/// writes them in capitals ("USA", "MSA", "GA4"), never through spelling tolerance.
const SHORT_LINK_KEY: usize = 3;

/// One entity found by the whole-name query, with every key it can match on.
struct LinkCandidate {
    id: i64,
    name: String,
    keys: Vec<String>,
    mentions: i32,
}

/// Keep the candidates whose matching name or alias is specific enough, and
/// rank them by the length of the text that actually matched, so a short
/// alias cannot inherit the weight of a long canonical name.
fn pick_linked(query: &str, candidates: Vec<LinkCandidate>) -> Vec<(i64, String)> {
    let padded = format!(" {} ", phonetic_key(&canonical_key(query)));
    let capitals: BTreeSet<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().any(char::is_alphabetic) && !word.chars().any(char::is_lowercase))
        .map(|word| word.to_lowercase())
        .collect();
    let mut scored: Vec<(usize, i32, i64, String)> = Vec::new();
    for candidate in candidates {
        let best = candidate
            .keys
            .iter()
            .filter(|key| {
                let phonetic = phonetic_key(key);
                if !padded.contains(&format!(" {phonetic} ")) {
                    return false;
                }
                if LINK_STOPWORDS.contains(&key.as_str()) || LINK_STOPWORDS.contains(&phonetic.as_str()) {
                    return false;
                }
                let letters = key.chars().filter(|c| !c.is_whitespace()).count();
                letters > SHORT_LINK_KEY || (letters >= 2 && capitals.contains(key.as_str()))
            })
            .map(|key| key.chars().count())
            .max();
        if let Some(length) = best {
            scored.push((length, candidate.mentions, candidate.id, candidate.name));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    scored.into_iter().take(MAX_LINKED_ENTITIES as usize).map(|(_, _, id, name)| (id, name)).collect()
}

/// Entities named in a query: whole-name matches on a spelling-tolerant
/// key (see `pick_linked` for which matches count), else a word search over names.
pub(crate) async fn link_entities(client: &Client, key: &str, query: &str, viewer: &str) -> Result<Vec<(i64, String)>, String> {
    let padded = format!(" {} ", phonetic_key(&canonical_key(query)));
    let candidates: Vec<LinkCandidate> = client
        .query(
            &format!(
                "SELECT id, name, canonical_key, alias_keys, mention_count FROM llmwiki_kg_entities \
                 WHERE project_key = $1 AND (cardinality(acl) = 0 OR $3 = ANY(acl)) AND ( \
                   position(' ' || {} || ' ' IN $2) > 0 OR \
                   EXISTS (SELECT 1 FROM unnest(alias_keys) a WHERE position(' ' || {} || ' ' IN $2) > 0)) \
                 ORDER BY mention_count DESC LIMIT 64",
                sql_phonetic("canonical_key"),
                sql_phonetic("a")
            ),
            &[&key, &padded, &viewer],
        )
        .await
        .map_err(|err| format!("entity linking failed: {err}"))?
        .into_iter()
        .map(|row| {
            let mut keys: Vec<String> = row.get(3);
            keys.push(row.get(2));
            LinkCandidate { id: row.get(0), name: row.get(1), keys, mentions: row.get(4) }
        })
        .collect();
    let mut linked = pick_linked(query, candidates);
    let full_tsquery = graph_tsquery(query, &BTreeSet::new());
    // Word search over entity names only when no whole name matched, so a
    // numeral such as "II" cannot pull in every king with that number.
    if linked.is_empty() {
        if let Some(tsquery) = full_tsquery.as_deref() {
            let rows = client
                .query(
                    "SELECT id, name FROM llmwiki_kg_entities WHERE project_key = $1 AND (cardinality(acl) = 0 OR $4 = ANY(acl)) AND \
                     to_tsvector('simple', search_text) @@ to_tsquery('simple', $2) \
                     ORDER BY mention_count DESC LIMIT $3",
                    &[&key, &tsquery, &5i64, &viewer],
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
    viewer: &str,
) -> Result<Option<GraphEvidence>, String> {
    graph_evidence_near(client, key, query, max_facts, &[], viewer).await
}

/// Like [`graph_evidence`], and also matching by meaning: `near` lists the
/// passages closest to the question by embedding (best first), and facts
/// extracted from them are candidates whatever their wording.
pub async fn graph_evidence_near(
    client: &Client,
    key: &str,
    query: &str,
    max_facts: i64,
    near: &[(String, i32)],
    viewer: &str,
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
    let linked = link_entities(client, key, query, viewer).await?;
    let full_tsquery = if linked.is_empty() { graph_pair_tsquery(query) } else { graph_tsquery(query, &BTreeSet::new()) };
    if linked.is_empty() && full_tsquery.is_none() && near.is_empty() {
        return Ok(Some(GraphEvidence::default()));
    }
    let near_paths: Vec<String> = near.iter().map(|(p, _)| p.clone()).collect();
    let near_chunks: Vec<i32> = near.iter().map(|(_, i)| *i).collect();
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
                    s.entity_type, o.entity_type, f.valid_to \
             FROM llmwiki_kg_facts f JOIN llmwiki_kg_entities s ON s.id = f.subject_id \
             LEFT JOIN llmwiki_kg_entities o ON o.id = f.object_id \
             LEFT JOIN LATERAL ( \
               SELECT min(t.r) AS near_rank FROM llmwiki_kg_evidence e \
               JOIN unnest($8::text[], $9::int[]) WITH ORDINALITY AS t(p, i, r) ON e.source_path = t.p AND e.chunk_index = t.i \
               WHERE e.fact_id = f.id AND e.project_key = $1) n ON true \
             WHERE f.project_key = $1 AND f.invalid_at IS NULL AND (cardinality(f.acl) = 0 OR $10 = ANY(f.acl)) AND ( \
               f.subject_id = ANY($2) OR f.object_id = ANY($2) OR n.near_rank IS NOT NULL OR \
               ($6 <> '' AND to_tsvector('simple', f.statement) @@ to_tsquery('simple', $6) \
                AND ($7 = '' OR to_tsvector('simple', f.statement) @@ to_tsquery('simple', $7)))) \
             ORDER BY ( \
               CASE WHEN n.near_rank IS NOT NULL THEN 2.0 / n.near_rank::float8 ELSE 0.0 END \
             + 
               CASE WHEN f.subject_id = $4 OR f.object_id = $4 THEN 2.0 ELSE 0.0 END \
             + CASE WHEN f.subject_id = ANY($2) AND f.object_id = ANY($2) THEN 1.0 ELSE 0.0 END \
             + CASE WHEN $5 <> '' AND to_tsvector('simple', f.statement) @@ to_tsquery('simple', $5) THEN 3.0 ELSE 0.0 END \
             + CASE WHEN $6 <> '' THEN 5.0 * ts_rank(to_tsvector('simple', f.statement), to_tsquery('simple', $6)) ELSE 0.0 END \
             + f.confidence \
             - CASE WHEN f.valid_to IS NOT NULL THEN 2.0 ELSE 0.0 END) DESC, f.id \
             LIMIT $3",
            &[&key, &ids, &max_facts, &primary, &residual_tsquery, &full_tsquery, &name_tsquery, &near_paths, &near_chunks, &viewer],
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
                    valid_to: row.get(9),
                },
            )
        })
        .collect();
    let fact_ids: Vec<i64> = facts.iter().map(|(id, _)| *id).collect();
    let mut by_fact = load_evidence(client, &fact_ids, false).await?;
    // Facts known only from superseded document versions rank after current
    // ones and are marked, so an update's values win.
    let versions = crate::commands::doc_versions::project_versions(client, key).await.unwrap_or_default();
    let links = crate::commands::section_links::project_links(client, key, &versions).await.unwrap_or_default();
    for (id, fact) in facts.iter_mut() {
        fact.evidence = by_fact.remove(id).unwrap_or_default();
        // Superseded when every source passage is in an older version — and,
        // where section links exist, in a section the update replaced.
        let superseded: Vec<&String> = fact
            .evidence
            .iter()
            .filter_map(|e| {
                let by = versions.get(&e.source_path).and_then(|v| v.superseded_by.as_ref())?;
                let sectioned = links.iter().any(|l| l.older_source == e.source_path);
                let replaced = links.iter().any(|l| {
                    l.older_source == e.source_path && l.older_section == e.heading && l.relation == "replaces"
                });
                (!sectioned || replaced).then_some(by)
            })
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

async fn load_evidence(
    client: &Client,
    fact_ids: &[i64],
    include_history: bool,
) -> Result<BTreeMap<i64, Vec<GraphEvidenceRef>>, String> {
    // Evidence resolves to its passage by content hash, so a passage that
    // moved keeps its citation; retired evidence resolves via history.
    let rows = client
        .query(
            "SELECT e.fact_id, e.source_path, COALESCE(c.chunk_index, e.chunk_index), COALESCE(c.page_start, h.page_start), \
                    e.quote, COALESCE(c.media_path, h.media_path), e.retired_at IS NOT NULL, COALESCE(c.heading_path, h.heading_path, '') \
             FROM llmwiki_kg_evidence e \
             LEFT JOIN llmwiki_source_chunks c ON c.project_key = e.project_key AND c.source_path = e.source_path \
               AND c.content_hash = e.chunk_hash \
             LEFT JOIN LATERAL (SELECT hh.page_start, hh.media_path, hh.heading_path FROM llmwiki_source_chunks_history hh \
               WHERE hh.project_key = e.project_key AND hh.source_path = e.source_path AND hh.content_hash = e.chunk_hash \
               ORDER BY hh.valid_to DESC LIMIT 1) h ON c.id IS NULL \
             WHERE e.fact_id = ANY($1) AND ($2 OR e.retired_at IS NULL) ORDER BY e.retired_at NULLS FIRST, e.source_path, e.chunk_index",
            &[&fact_ids, &include_history],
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
            retired: row.get(6),
            heading: row.get(7),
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
        statement: match (&fact.superseded_by, &fact.valid_to) {
            (Some(_), _) => format!("{} (older version)", fact.statement),
            (None, Some(until)) => format!("{} (until {until}; a newer statement replaced it)", fact.statement),
            (None, None) => fact.statement.clone(),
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
    /// When the graph recorded the fact, and when its evidence was replaced
    /// (`None` while current).
    pub recorded_from: Option<String>,
    pub invalid_at: Option<String>,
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
    include_history: bool,
    viewer: &str,
) -> Result<Neighborhood, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let limit = limit.clamp(10, 500);
    let (focus, overview): (Vec<i64>, bool) = match (entity_id, query.map(str::trim).filter(|q| !q.is_empty())) {
        (Some(id), _) => (vec![id], false),
        (None, Some(q)) => (link_entities(&client, &key, q, viewer).await?.into_iter().map(|(id, _)| id).collect(), false),
        (None, None) => {
            let rows = client
                .query(
                    "SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 AND (cardinality(acl) = 0 OR $2 = ANY(acl)) \
                     ORDER BY mention_count DESC, id LIMIT 40",
                    &[&key, &viewer],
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
                "SELECT f.id, f.subject_id, f.object_id, f.object_value, f.predicate, f.statement, f.valid_from, \
                        to_char(f.recorded_from, 'YYYY-MM-DD HH24:MI'), to_char(f.invalid_at, 'YYYY-MM-DD HH24:MI') \
                 FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND ($4 OR f.invalid_at IS NULL) AND {edge_filter} \
                 AND (cardinality(f.acl) = 0 OR $5 = ANY(f.acl)) \
                 ORDER BY f.invalid_at NULLS FIRST, f.confidence DESC, f.id LIMIT $3"
            ),
            &[&key, &focus, &limit, &include_history, &viewer],
        )
        .await
        .map_err(|err| db_error("neighbourhood facts failed", err))?;
    let mut edges: Vec<NeighborhoodEdge> = rows
        .into_iter()
        .map(|row| NeighborhoodEdge {
            id: row.get(0),
            recorded_from: row.get(7),
            invalid_at: row.get(8),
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
    let mut evidence = load_evidence(&client, &edge_ids, include_history).await?;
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

// ── Evidence map: fields, clusters, categories ──────────────────────────
//
// The entity/fact graph stays the evidence. The map is one area per source
// document, then the groups of entities inside that document, then the kinds
// of entity, then the entities themselves.

#[derive(Debug, Clone)]
struct DraftMember {
    id: i64,
    name: String,
    entity_type: String,
    mentions: i32,
}

#[derive(Debug, Clone)]
struct DraftCluster {
    name: String,
    summary: String,
    members: Vec<DraftMember>,
}

#[derive(Debug, Clone)]
struct DraftField {
    name: String,
    summary: String,
    role: &'static str,
    source_path: String,
    clusters: Vec<DraftCluster>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AtlasExample {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AtlasCategory {
    pub name: String,
    pub count: i64,
    pub examples: Vec<AtlasExample>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AtlasCluster {
    pub id: i64,
    pub name: String,
    pub summary: String,
    pub categories: Vec<AtlasCategory>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AtlasField {
    pub id: i64,
    pub name: String,
    pub summary: String,
    pub role: String,
    pub source_path: String,
    pub clusters: Vec<AtlasCluster>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Atlas {
    pub named: bool,
    pub fields: Vec<AtlasField>,
}

fn phrase_from_examples(examples: &[String], fallback: &str) -> String {
    let picks: Vec<&str> = examples.iter().map(String::as_str).filter(|name| !name.trim().is_empty() && name.chars().count() <= 32).take(2).collect();
    match picks.as_slice() {
        [a, b] => format!("{a} · {b}"),
        [a] => (*a).to_string(),
        _ => fallback.to_string(),
    }
}

/// Readable title for a source file. The history textbook's filename is
/// `BA-1ST(History)-History of India up to 1206 AD.pdf`; the map should say
/// the book, not the course code.
fn document_title(path: &str) -> String {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = file.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(file).replace('_', " ");
    let stem = stem.split(")-").last().unwrap_or(&stem).trim();
    let stem = stem.trim_start_matches("Execution version - ").trim();
    let mut parts: Vec<&str> = stem
        .split(" - ")
        .map(str::trim)
        .filter(|part| !part.is_empty() && !part.trim_matches(|c: char| c == '(' || c == ')' || c.is_whitespace()).chars().all(|c| c.is_ascii_digit()))
        .collect();
    if let Some(last) = parts.last().copied() {
        let trimmed = last.trim_end_matches(|c: char| c.is_ascii_digit() || c.is_whitespace() || c == '.' || c == 'v');
        if trimmed.len() + 3 < last.len() {
            parts.pop();
            if !trimmed.is_empty() {
                parts.push(trimmed.trim());
            }
        }
    }
    let title = parts.join(" — ");
    if title.is_empty() { stem.to_string() } else { title }
}

/// Split entity ids that share facts. Entities with no facts stay together
/// in one trailing group. More than eight groups are merged into a neighbor.
fn group_ids(ids: &[i64], edges: &[(i64, i64)]) -> Vec<Vec<i64>> {
    if ids.is_empty() {
        return Vec::new();
    }
    let set: BTreeSet<i64> = ids.iter().copied().collect();
    let mut adj: HashMap<i64, Vec<i64>> = HashMap::new();
    for (left, right) in edges {
        if left != right && set.contains(left) && set.contains(right) {
            adj.entry(*left).or_default().push(*right);
            adj.entry(*right).or_default().push(*left);
        }
    }
    let mut label: HashMap<i64, i64> = ids.iter().copied().map(|id| (id, id)).collect();
    for _ in 0..8 {
        let snapshot = label.clone();
        for id in ids {
            let mut scores: HashMap<i64, i64> = HashMap::new();
            if let Some(neighbors) = adj.get(id) {
                for neighbor in neighbors {
                    if let Some(lab) = snapshot.get(neighbor) {
                        *scores.entry(*lab).or_default() += 1;
                    }
                }
            }
            if let Some((best, _)) = scores.into_iter().max_by_key(|(_, score)| *score) {
                label.insert(*id, best);
            }
        }
    }
    let mut groups: HashMap<i64, Vec<i64>> = HashMap::new();
    for id in ids {
        groups.entry(*label.get(id).unwrap_or(id)).or_default().push(*id);
    }
    let mut connected = Vec::new();
    let mut isolates = Vec::new();
    for group in groups.into_values() {
        let has_edge = group.iter().any(|id| adj.get(id).is_some_and(|neighbors| !neighbors.is_empty()));
        if has_edge {
            connected.push(group);
        } else {
            isolates.extend(group);
        }
    }
    if !isolates.is_empty() {
        connected.push(isolates);
    }
    while connected.len() > 8 {
        connected.sort_by_key(|group| group.len());
        let small = connected.remove(0);
        let mut best = connected.len().saturating_sub(1);
        let mut best_weight = 0usize;
        for (index, group) in connected.iter().enumerate() {
            let present: BTreeSet<i64> = group.iter().copied().collect();
            let weight = small.iter().filter(|id| adj.get(id).is_some_and(|neighbors| neighbors.iter().any(|neighbor| present.contains(neighbor)))).count();
            if weight > best_weight {
                best_weight = weight;
                best = index;
            }
        }
        if let Some(host) = connected.get_mut(best) {
            host.extend(small);
        }
    }
    connected
}

fn fold_document(source_path: &str, nodes: &[DraftMember], edges: &[(i64, i64)]) -> DraftField {
    let title = document_title(source_path);
    let by_id: HashMap<i64, &DraftMember> = nodes.iter().map(|node| (node.id, node)).collect();
    let ids: Vec<i64> = nodes.iter().map(|node| node.id).collect();
    let mut groups = if nodes.len() <= 12 { vec![ids.clone()] } else { group_ids(&ids, edges) };
    if groups.is_empty() {
        groups.push(ids);
    }
    let mut clusters = Vec::new();
    for group in groups {
        let mut members: Vec<DraftMember> = group.iter().filter_map(|id| by_id.get(id).map(|node| (*node).clone())).collect();
        members.sort_by(|a, b| b.mentions.cmp(&a.mentions).then_with(|| a.name.cmp(&b.name)));
        let names: Vec<String> = members.iter().map(|member| member.name.clone()).collect();
        let name = phrase_from_examples(&names, &title);
        let summary = format!("{} entities", members.len());
        clusters.push(DraftCluster { name, summary, members });
    }
    clusters.sort_by_key(|cluster| std::cmp::Reverse(cluster.members.len()));
    DraftField {
        name: title.clone(),
        summary: format!("{source_path} · {} entities", nodes.len()),
        role: "subject",
        source_path: source_path.to_string(),
        clusters,
    }
}

fn looks_like_a_copied_level(name: &str) -> bool {
    let name = name.trim().to_lowercase();
    matches!(name.as_str(), "domain" | "domains" | "sub-domain" | "subdomain" | "subdomains" | "core" | "general" | "ontology" | "type" | "types" | "person" | "place" | "concept" | "organization" | "product" | "event" | "document" | "role" | "other")
        || name.contains("sub-domain")
        || name.contains("subdomain")
}

fn disambiguate_field_names(fields: &mut [DraftField]) {
    let mut used: BTreeSet<String> = BTreeSet::new();
    for field in fields {
        let base = field.name.clone();
        let mut name = base.clone();
        let mut n = 2;
        while !used.insert(name.clone()) {
            name = format!("{base} {n}");
            n += 1;
        }
        field.name = name;
    }
}

async fn replace_atlas(client: &Client, key: &str, fields: &[DraftField], named: bool) -> Result<(), String> {
    client.execute("DELETE FROM llmwiki_kg_category_place WHERE project_key = $1", &[&key]).await.map_err(|err| db_error("evidence map reset failed", err))?;
    client.execute("DELETE FROM llmwiki_kg_clusters WHERE project_key = $1", &[&key]).await.map_err(|err| db_error("evidence map reset failed", err))?;
    client.execute("DELETE FROM llmwiki_kg_fields WHERE project_key = $1", &[&key]).await.map_err(|err| db_error("evidence map reset failed", err))?;
    for (fi, field) in fields.iter().enumerate() {
        let field_id: i64 = client
            .query_one(
                "INSERT INTO llmwiki_kg_fields (project_key, name, summary, role, position, source_path) VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
                &[&key, &field.name, &field.summary, &field.role, &(fi as i32), &field.source_path],
            )
            .await
            .map_err(|err| db_error("evidence map field failed", err))?
            .get(0);
        for (ci, cluster) in field.clusters.iter().enumerate() {
            let cluster_id: i64 = client
                .query_one(
                    "INSERT INTO llmwiki_kg_clusters (project_key, field_id, name, summary, position) VALUES ($1, $2, $3, $4, $5) RETURNING id",
                    &[&key, &field_id, &cluster.name, &cluster.summary, &(ci as i32)],
                )
                .await
                .map_err(|err| db_error("evidence map cluster failed", err))?
                .get(0);
            for member in &cluster.members {
                client
                    .execute("INSERT INTO llmwiki_kg_cluster_member (cluster_id, entity_id) VALUES ($1, $2) ON CONFLICT DO NOTHING", &[&cluster_id, &member.id])
                    .await
                    .map_err(|err| db_error("evidence map member failed", err))?;
            }
        }
    }
    client
        .execute(
            "INSERT INTO llmwiki_kg_atlas (project_key, named, arranged_at, map_version) VALUES ($1, $2, now(), 2) \
             ON CONFLICT (project_key) DO UPDATE SET named = EXCLUDED.named, arranged_at = now(), map_version = 2",
            &[&key, &named],
        )
        .await
        .map_err(|err| db_error("evidence map flag failed", err))?;
    Ok(())
}

fn categories_from_members(members: &mut Vec<(String, i32, i64, String)>) -> Vec<AtlasCategory> {
    let mut grouped: BTreeMap<String, Vec<(i32, i64, String)>> = BTreeMap::new();
    for (entity_type, mentions, id, name) in members.drain(..) {
        grouped.entry(entity_type).or_default().push((mentions, id, name));
    }
    let mut categories: Vec<AtlasCategory> = grouped
        .into_iter()
        .map(|(name, mut rows)| {
            rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
            AtlasCategory {
                count: rows.len() as i64,
                examples: rows.iter().take(4).map(|(_, id, name)| AtlasExample { id: *id, name: name.clone() }).collect(),
                name,
            }
        })
        .collect();
    categories.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    categories
}

async fn read_atlas(client: &Client, key: &str) -> Result<Option<Atlas>, String> {
    let (named, version): (bool, i32) = match client.query_opt("SELECT named, map_version FROM llmwiki_kg_atlas WHERE project_key = $1", &[&key]).await {
        Ok(Some(row)) => (row.get(0), row.get(1)),
        Ok(None) => return Ok(None),
        Err(err) => return Err(db_error("evidence map flag failed", err)),
    };
    if version < 2 {
        return Ok(None);
    }
    let field_rows = client
        .query("SELECT id, name, summary, role, source_path FROM llmwiki_kg_fields WHERE project_key = $1 ORDER BY position, id", &[&key])
        .await
        .map_err(|err| db_error("evidence map fields failed", err))?;
    if field_rows.is_empty() {
        return Ok(None);
    }
    let cluster_rows = client
        .query("SELECT id, field_id, name, summary FROM llmwiki_kg_clusters WHERE project_key = $1 ORDER BY position, id", &[&key])
        .await
        .map_err(|err| db_error("evidence map clusters failed", err))?;
    let member_rows = client
        .query(
            "SELECT m.cluster_id, e.entity_type, e.mention_count, e.id, e.name \
             FROM llmwiki_kg_cluster_member m \
             JOIN llmwiki_kg_clusters c ON c.id = m.cluster_id \
             JOIN llmwiki_kg_entities e ON e.id = m.entity_id \
             WHERE c.project_key = $1",
            &[&key],
        )
        .await
        .map_err(|err| db_error("evidence map members failed", err))?;
    let mut members: HashMap<i64, Vec<(String, i32, i64, String)>> = HashMap::new();
    for row in member_rows {
        let cluster_id: i64 = row.get(0);
        members.entry(cluster_id).or_default().push((row.get(1), row.get(2), row.get(3), row.get(4)));
    }
    let mut clusters_by_field: HashMap<i64, Vec<AtlasCluster>> = HashMap::new();
    for row in cluster_rows {
        let id: i64 = row.get(0);
        let field_id: i64 = row.get(1);
        let mut rows = members.remove(&id).unwrap_or_default();
        clusters_by_field.entry(field_id).or_default().push(AtlasCluster {
            id,
            name: row.get(2),
            summary: row.get(3),
            categories: categories_from_members(&mut rows),
        });
    }
    let fields = field_rows
        .into_iter()
        .map(|row| {
            let id: i64 = row.get(0);
            AtlasField {
                id,
                name: row.get(1),
                summary: row.get(2),
                role: row.get(3),
                source_path: row.get(4),
                clusters: clusters_by_field.remove(&id).unwrap_or_default(),
            }
        })
        .filter(|field| field.clusters.iter().any(|cluster| cluster.categories.iter().any(|category| category.count > 0)))
        .collect();
    Ok(Some(Atlas { named, fields }))
}

async fn document_fields(client: &Client, key: &str, viewer: &str) -> Result<Vec<DraftField>, String> {
    let entity_rows = client
        .query(
            "SELECT e.id, e.name, e.entity_type, e.mention_count, ev.source_path \
             FROM llmwiki_kg_evidence ev \
             JOIN llmwiki_kg_facts f ON f.id = ev.fact_id AND f.invalid_at IS NULL \
             JOIN llmwiki_kg_entities e ON e.id = f.subject_id OR e.id = f.object_id \
             WHERE ev.project_key = $1 AND ev.retired_at IS NULL AND ev.source_path LIKE 'raw/sources/%' \
               AND (cardinality(e.acl) = 0 OR $2 = ANY(e.acl)) \
             GROUP BY e.id, e.name, e.entity_type, e.mention_count, ev.source_path",
            &[&key, &viewer],
        )
        .await
        .map_err(|err| db_error("evidence map sources failed", err))?;
    let edge_rows = client
        .query(
            "SELECT f.subject_id, f.object_id, ev.source_path \
             FROM llmwiki_kg_facts f \
             JOIN llmwiki_kg_evidence ev ON ev.fact_id = f.id AND ev.retired_at IS NULL \
             WHERE f.project_key = $1 AND f.invalid_at IS NULL AND f.object_id IS NOT NULL AND ev.source_path LIKE 'raw/sources/%' \
             GROUP BY f.subject_id, f.object_id, ev.source_path",
            &[&key],
        )
        .await
        .map_err(|err| db_error("evidence map source links failed", err))?;
    let mut nodes: HashMap<String, Vec<DraftMember>> = HashMap::new();
    for row in entity_rows {
        let source: String = row.get(4);
        nodes.entry(source).or_default().push(DraftMember { id: row.get(0), name: row.get(1), entity_type: row.get(2), mentions: row.get(3) });
    }
    let mut edges: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for row in edge_rows {
        let source: String = row.get(2);
        edges.entry(source).or_default().push((row.get(0), row.get(1)));
    }
    let mut sources: Vec<String> = nodes.keys().cloned().collect();
    sources.sort_by_key(|source| std::cmp::Reverse(nodes.get(source).map(|rows| rows.len()).unwrap_or(0)));
    let mut fields = Vec::new();
    for source in sources {
        let members = nodes.remove(&source).unwrap_or_default();
        if members.is_empty() {
            continue;
        }
        let links = edges.remove(&source).unwrap_or_default();
        fields.push(fold_document(&source, &members, &links));
    }
    disambiguate_field_names(&mut fields);
    Ok(fields)
}

pub async fn load_atlas(project_path: &str, viewer: &str) -> Result<Atlas, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    if let Some(atlas) = read_atlas(&client, &key).await? {
        return Ok(atlas);
    }
    let fields = document_fields(&client, &key, viewer).await?;
    if fields.is_empty() {
        return Ok(Atlas::default());
    }
    replace_atlas(&client, &key, &fields, false).await?;
    read_atlas(&client, &key).await?.ok_or_else(|| "evidence map was not stored".to_string())
}

fn cluster_name_prompt(atlas: &Atlas) -> String {
    let mut out = String::from("Rename the groups inside each source document. Keep every group inside its document.\n\n");
    for field in &atlas.fields {
        out.push_str(&format!("Document {} (id {}): {}\n", field.name, field.id, field.source_path));
        for cluster in &field.clusters {
            let examples = cluster.categories.iter().flat_map(|category| category.examples.iter().map(|example| example.name.as_str())).take(6).collect::<Vec<_>>().join(", ");
            out.push_str(&format!("- cluster {} currently \"{}\" examples: {examples}\n", cluster.id, cluster.name));
        }
    }
    out.push_str(
        "\nReturn JSON only: {\"clusters\":[{\"id\":1,\"name\":\"\",\"summary\":\"\"}]}\n\
         Names are 2 to 5 words taken from the examples. Do not use the words domain, subdomain, sub-domain, ontology, or type.\n\
         Do not rename a cluster to person, place, concept, organization, product, event, document, role, or other.",
    );
    out
}

pub async fn arrange_atlas(project_path: &str, llm: &LlmClient, viewer: &str) -> Result<Atlas, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let atlas = load_atlas(project_path, viewer).await?;
    if atlas.fields.is_empty() {
        return Ok(atlas);
    }
    let raw = llm.generate_text("You name groups inside one source document. Return JSON.", &cluster_name_prompt(&atlas), &[]).await?;
    let start = raw.find('{');
    let end = raw.rfind('}');
    if let (Some(start), Some(end)) = (start, end) {
        if let Ok(value) = serde_json::from_str::<Value>(&raw[start..=end]) {
            let known: BTreeSet<i64> = atlas.fields.iter().flat_map(|field| field.clusters.iter().map(|cluster| cluster.id)).collect();
            if let Some(clusters) = value.get("clusters").and_then(Value::as_array) {
                for cluster in clusters {
                    let Some(id) = cluster.get("id").and_then(Value::as_i64) else { continue };
                    if !known.contains(&id) {
                        continue;
                    }
                    let name = cluster.get("name").and_then(Value::as_str).unwrap_or("").trim();
                    if name.is_empty() || looks_like_a_copied_level(name) {
                        continue;
                    }
                    let summary = cluster.get("summary").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    let name = name.to_string();
                    client
                        .execute("UPDATE llmwiki_kg_clusters SET name = $1, summary = CASE WHEN $2 = '' THEN summary ELSE $2 END WHERE id = $3 AND project_key = $4", &[&name, &summary, &id, &key])
                        .await
                        .map_err(|err| db_error("evidence map rename failed", err))?;
                }
            }
        }
    }
    client
        .execute("UPDATE llmwiki_kg_atlas SET named = true, map_version = 2, arranged_at = now() WHERE project_key = $1", &[&key])
        .await
        .map_err(|err| db_error("evidence map flag failed", err))?;
    read_atlas(&client, &key).await?.ok_or_else(|| "evidence map was not stored".to_string())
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
pub async fn kg_resolve_duplicates(app: tauri::AppHandle, project_id: String, project_path: String, apply: Option<bool>) -> Result<crate::commands::graph_quality::ResolveOutcome, String> {
    let llm = crate::api_server::llm_config_for_project(&app, &project_id).ok_or("Configure a chat model to review duplicates")?;
    run_guarded_async("kg_resolve_duplicates", async move {
        crate::commands::graph_quality::resolve_duplicates(&project_path, &llm, apply.unwrap_or(false), 20).await
    })
    .await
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
    include_history: Option<bool>,
) -> Result<Neighborhood, String> {
    run_guarded_async("kg_neighborhood", async move {
        // Desktop: one local person; facts private to someone else never exist here.
        neighborhood(&project_path, query.as_deref(), entity_id, limit.unwrap_or(150), include_history.unwrap_or(false), "").await
    })
    .await
}

#[tauri::command]
pub async fn kg_atlas(project_path: String) -> Result<Atlas, String> {
    run_guarded_async("kg_atlas", async move { load_atlas(&project_path, "").await }).await
}

#[tauri::command]
pub async fn kg_arrange(app: tauri::AppHandle, project_id: String, project_path: String) -> Result<Atlas, String> {
    run_guarded_async("kg_arrange", async move {
        let llm = crate::api_server::llm_config_for_project(&app, &project_id)
            .ok_or_else(|| "Configure a chat model to name the evidence map".to_string())?;
        let client = LlmClient::new(llm)?;
        arrange_atlas(&project_path, &client, "").await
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

    #[test]
    fn evidence_map_is_one_area_per_source_document() {
        let title = document_title("raw/sources/BA-1ST(History)-History of India up to 1206 AD.pdf");
        assert_eq!(title, "History of India up to 1206 AD");
        assert_eq!(document_title("raw/sources/Lucid_Air_Car_Manual.pdf"), "Lucid Air Car Manual");
        let nodes = vec![
            DraftMember { id: 1, name: "Ashoka".into(), entity_type: "person".into(), mentions: 9 },
            DraftMember { id: 2, name: "Mauryan Empire".into(), entity_type: "organization".into(), mentions: 8 },
            DraftMember { id: 3, name: "Pataliputra".into(), entity_type: "place".into(), mentions: 4 },
            DraftMember { id: 4, name: "Lucid Air".into(), entity_type: "product".into(), mentions: 7 },
            DraftMember { id: 5, name: "DreamDrive".into(), entity_type: "product".into(), mentions: 6 },
            DraftMember { id: 6, name: "Glass Cockpit".into(), entity_type: "concept".into(), mentions: 3 },
            DraftMember { id: 7, name: "Pilot Panel".into(), entity_type: "product".into(), mentions: 2 },
            DraftMember { id: 8, name: "Service Center".into(), entity_type: "organization".into(), mentions: 2 },
            DraftMember { id: 9, name: "Battery".into(), entity_type: "product".into(), mentions: 2 },
            DraftMember { id: 10, name: "Warranty".into(), entity_type: "document".into(), mentions: 2 },
            DraftMember { id: 11, name: "Tire".into(), entity_type: "product".into(), mentions: 1 },
            DraftMember { id: 12, name: "TPMS".into(), entity_type: "concept".into(), mentions: 1 },
            DraftMember { id: 13, name: "ADAS".into(), entity_type: "concept".into(), mentions: 1 },
        ];
        let edges = vec![(1, 2), (2, 3), (1, 3), (4, 5), (5, 6), (4, 6), (7, 8), (9, 10), (11, 12), (12, 13)];
        let field = fold_document("raw/sources/BA-1ST(History)-History of India up to 1206 AD.pdf", &nodes, &edges);
        assert_eq!(field.name, "History of India up to 1206 AD");
        assert!(field.source_path.ends_with("History of India up to 1206 AD.pdf"));
        assert!(field.clusters.len() > 1, "{:?}", field.clusters.iter().map(|cluster| &cluster.name).collect::<Vec<_>>());
        assert!(field.clusters.iter().all(|cluster| cluster.name != "concept" && cluster.name != "person"));
        let placed: BTreeSet<i64> = field.clusters.iter().flat_map(|cluster| cluster.members.iter().map(|member| member.id)).collect();
        assert_eq!(placed.len(), nodes.len());
    }

    #[test]
    fn project_ontology_shapes_extraction() {
        let o: Ontology = serde_json::from_value(serde_json::json!({
            "entityTypes": [{"name": "Customer", "description": "A company that buys from us"}, {"name": "SKU"}],
            "relations": [{"name": "signed contract", "description": "customer signed a contract"}],
            "instructions": "Record contract values with currency."
        }))
        .unwrap();
        let custom = o.type_names();
        assert_eq!(custom, vec!["customer", "sku"]);
        assert_eq!(resolve_type("Customer", &custom), "customer");
        assert_eq!(resolve_type("company", &custom), "organization");
        assert_eq!(resolve_type("gadget", &custom), "other");
        let system = extraction_system(Some(&o));
        assert!(system.contains("customer|sku|person|organization"), "{system}");
        assert!(system.contains("preferred predicate signed_contract"));
        assert!(system.contains("Record contract values with currency."));
        assert_eq!(extraction_system(None), EXTRACTION_SYSTEM);
        let mut changed = o.clone();
        changed.instructions.push('!');
        assert_ne!(o.fingerprint(), changed.fingerprint());
    }

    #[test]
    fn wording_only_fact_matches_need_two_words() {
        // Several words: every pair, never a single word on its own.
        let q = graph_pair_tsquery("planning for tahoe january trip").unwrap();
        assert!(q.contains(" & "), "{q}");
        assert!(!q.split(" | ").any(|part| !part.contains(" & ")), "{q}");
        // One usable word stays a single-word query.
        let one = graph_pair_tsquery("Ashoka").unwrap();
        assert!(!one.contains('&'), "{one}");
        assert!(graph_pair_tsquery("a an").is_none());
    }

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

    /// Fake chat server for the policy text that counts extraction calls.
    fn spawn_counting_llm() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut body = String::new();
                let _ = std::io::Read::read_to_string(request.as_reader(), &mut body);
                let value: Value = serde_json::from_str(&body).unwrap_or_default();
                let prompt = value["messages"].as_array().and_then(|m| m.last()).and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
                let mut chunk = 0i64;
                let mut facts = Vec::new();
                for line in prompt.lines() {
                    if let Some(rest) = line.strip_prefix("[chunk ") {
                        chunk = rest.split(']').next().unwrap_or("0").parse().unwrap_or(0);
                    }
                    for threshold in ["Rs 1499", "Rs 1999"] {
                        if line.contains(&format!("free for orders of {threshold}")) {
                            facts.push(serde_json::json!({"subject":"Standard shipping","predicate":"free_shipping_threshold","object":threshold,"object_is_entity":false,"statement":format!("Standard shipping is free for orders of {threshold} or more."),"chunk":chunk,"quote":threshold}));
                        }
                    }
                    if line.contains("before 2:00 PM IST") {
                        facts.push(serde_json::json!({"subject":"Same-day processing","predicate":"cutoff","object":"2:00 PM IST","object_is_entity":false,"statement":"Orders before 2:00 PM IST are processed the same day.","chunk":chunk,"quote":"before 2:00 PM IST"}));
                    }
                }
                let content = serde_json::json!({ "entities": [{"name":"Standard shipping","type":"concept"},{"name":"Same-day processing","type":"concept"}], "facts": facts }).to_string();
                let response = serde_json::json!({"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]});
                let _ = request.respond(
                    tiny_http::Response::from_string(response.to_string())
                        .with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap()),
                );
            }
        });
        (format!("http://{addr}"), calls)
    }

    /// Editing one section re-extracts only that section; its old fact is
    /// closed (history), the untouched fact stays current.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn graph_keeps_fact_history_across_revisions() {
        use crate::commands::source_index::tests::{fake_embedding_config, policy_text};
        use crate::commands::source_index::{index_source, set_active_config, SourceIndexConfig};
        use std::sync::atomic::Ordering;
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let (llm_url, calls) = spawn_counting_llm();
        let llm: LlmConfig = serde_json::from_value(serde_json::json!({"provider":"custom","model":"fake-extractor","customEndpoint":llm_url})).unwrap();
        let root = std::env::temp_dir().join(format!("llm-wiki-kg-history-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("raw/sources")).unwrap();
        let project = root.to_string_lossy().to_string();
        let file = root.join("raw/sources/policy.txt");
        let rel = "raw/sources/policy.txt";
        std::fs::write(&file, policy_text("1.0", "1 November 2026", "Rs 1499", "Rs 99")).unwrap();
        index_source(&project, rel, &embedding, false).await.unwrap();
        assert_eq!(build_source_graph(&project, rel, &llm, false).await.unwrap().status, "built");
        let first_calls = calls.load(Ordering::SeqCst);

        std::fs::write(&file, policy_text("2.0", "1 December 2026", "Rs 1999", "Rs 129")).unwrap();
        index_source(&project, rel, &embedding, false).await.unwrap();
        let updated = build_source_graph(&project, rel, &llm, false).await.unwrap();
        assert_eq!(updated.status, "updated", "{updated:?}");
        assert_eq!(calls.load(Ordering::SeqCst) - first_calls, 1, "only the changed passages are re-extracted");

        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let state = |statement: &'static str| {
            let client = client.clone();
            let key = key.clone();
            async move {
                client
                    .query_one(
                        "SELECT invalid_at IS NULL FROM llmwiki_kg_facts WHERE project_key = $1 AND statement LIKE $2",
                        &[&key, &format!("%{statement}%")],
                    )
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
            }
        };
        assert!(!state("Rs 1499").await, "old threshold fact is closed, not deleted");
        assert!(state("Rs 1999").await, "new threshold fact is current");
        assert!(state("2:00 PM IST").await, "untouched section's fact stays current");

        let current = neighborhood(&project, Some("Standard shipping"), None, 50, false, "").await.unwrap();
        assert!(current.edges.iter().all(|e| e.invalid_at.is_none()));
        let with_history = neighborhood(&project, Some("Standard shipping"), None, 50, true, "").await.unwrap();
        let old = with_history.edges.iter().find(|e| e.statement.contains("Rs 1499")).expect("history edge");
        assert!(old.invalid_at.is_some());
        assert!(old.evidence.iter().any(|e| e.retired), "{:?}", old.evidence);

        remove_source_graph(&project, rel).await.unwrap();
        crate::commands::source_index::remove_source(&project, rel).await.unwrap();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }

    /// Build → search → hybrid search → remove, against a real Postgres.
    /// `LLM_WIKI_TEST_PG_URL=postgres://localhost/llm_wiki cargo test knowledge_graph -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn conversation_facts_are_private_to_their_person() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = format!("/tmp/llm-wiki-kg-acl-{}", uuid::Uuid::new_v4());
        let key = project_key(&project);
        let client = active_client().await.unwrap();
        ensure_schema(&client).await.unwrap();
        let chunk = |i: i32, text: &str| ChunkText { index: i, hash: format!("h{i}"), heading: String::new(), page: None, content: text.into() };
        let fact = |s: &str, p: &str, o: &str, st: &str| ExtractedFact {
            subject: s.into(), predicate: p.into(), object: o.into(), object_is_entity: Some(true),
            statement: st.into(), chunk: Some(1), quote: st.into(), ..Default::default()
        };
        let entity = |n: &str| ExtractedEntity { name: n.into(), entity_type: "organization".into(), ..Default::default() };
        // A shared document fact, and one fact Asha stated in her chat.
        let doc = Extraction { entities: vec![entity("Northstar"), entity("TrailPoints")], facts: vec![fact("Northstar", "runs", "TrailPoints", "Northstar runs TrailPoints.")] };
        store_extractions_inner(&client, &key, "raw/sources/a.md", &[(doc, vec![chunk(1, "Northstar runs TrailPoints.")])], &["h1".into()], "m", &[], &HashMap::new()).await.unwrap();
        let chat = Extraction { entities: vec![entity("Northstar"), entity("Acme Ltd")], facts: vec![fact("Northstar", "acquires", "Acme Ltd", "Northstar is acquiring Acme Ltd.")] };
        store_extractions_inner(&client, &key, "conversations/s1", &[(chat, vec![chunk(1, "Northstar is acquiring Acme Ltd.")])], &["h1".into()], "m", &["usr_asha".into()], &HashMap::new()).await.unwrap();

        let facts = |e: GraphEvidence| e.facts.into_iter().map(|f| f.statement).collect::<Vec<_>>();
        let asha = facts(graph_evidence(&client, &key, "Northstar", 30, "usr_asha").await.unwrap().unwrap());
        let ravi = facts(graph_evidence(&client, &key, "Northstar", 30, "usr_ravi").await.unwrap().unwrap());
        assert!(asha.contains(&"Northstar is acquiring Acme Ltd.".to_string()), "{asha:?}");
        assert!(asha.contains(&"Northstar runs TrailPoints.".to_string()));
        assert!(!ravi.iter().any(|s| s.contains("Acme")), "{ravi:?}");
        assert!(ravi.contains(&"Northstar runs TrailPoints.".to_string()));
        // The Evidence graph: Ravi sees neither the fact nor the private entity.
        let ravi_hood = neighborhood(&project, None, None, 50, false, "usr_ravi").await.unwrap();
        assert!(!ravi_hood.nodes.iter().any(|n| n.name.contains("Acme")));
        assert!(!ravi_hood.edges.iter().any(|e| e.statement.contains("Acme")));
        let asha_hood = neighborhood(&project, Some("Northstar"), None, 50, false, "usr_asha").await.unwrap();
        assert!(asha_hood.edges.iter().any(|e| e.statement.contains("Acme")));
        // A document stating the same fact makes it shared.
        let doc2 = Extraction { entities: vec![], facts: vec![fact("Northstar", "acquires", "Acme Ltd", "Northstar is acquiring Acme Ltd.")] };
        store_extractions_inner(&client, &key, "raw/sources/b.md", &[(doc2, vec![chunk(1, "x")])], &["h1".into()], "m", &[], &HashMap::new()).await.unwrap();
        let ravi = facts(graph_evidence(&client, &key, "Northstar", 30, "usr_ravi").await.unwrap().unwrap());
        assert!(ravi.iter().any(|s| s.contains("Acme")), "{ravi:?}");
        for table in ["llmwiki_kg_evidence", "llmwiki_kg_facts", "llmwiki_kg_entities", "llmwiki_kg_chunks_done"] {
            client.execute(&format!("DELETE FROM {table} WHERE project_key = $1"), &[&key]).await.unwrap();
        }
        set_active_config(None);
    }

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

        let evidence = graph_evidence(&client, &key, "Who did Pulakesin II defeat?", 30, "").await.unwrap().unwrap();
        assert_eq!(evidence.entities.first().map(String::as_str), Some("Pulakesin II"), "{:?}", evidence.entities);
        let fact = evidence.facts.iter().find(|f| f.predicate == "defeated").unwrap();
        assert_eq!(fact.object, "Harshavardhana");
        assert_eq!(fact.evidence[0].page, Some(302));
        assert_eq!(evidence.chunks[0].1, 1);
        // Aliases link too, and regnal numbers keep kings apart.
        let alias = graph_evidence(&client, &key, "what did Pulakeshin II do", 30, "").await.unwrap().unwrap();
        assert_eq!(alias.entities.first().map(String::as_str), Some("Pulakesin II"));
        let founder = graph_evidence(&client, &key, "Pulakesin I", 30, "").await.unwrap().unwrap();
        assert!(founder.facts.iter().any(|f| f.predicate == "founded"), "{:?}", founder.facts);

        let refs = hybrid_search(&project, "Who did Pulakesin II defeat?", None, &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() })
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
        let hood = neighborhood(&project, Some("Pulakesin II"), None, 50, false, "").await.unwrap();
        assert!(hood.nodes.iter().any(|n| n.name == "Harshavardhana"), "{:?}", hood.nodes);
        assert!(hood.nodes.iter().any(|n| n.focus && n.name == "Pulakesin II"));
        assert!(hood.edges.iter().any(|e| e.predicate == "defeated" && e.evidence[0].page == Some(302)));
        let overview = neighborhood(&project, None, None, 50, false, "").await.unwrap();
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
        let figure_refs = hybrid_search(&project, "map of the Chalukya kingdom", None, &SourceSearchOptions { top_k: 5, max_chars: 8_000, prefer_paths: Vec::new(), viewer: String::new() })
            .await
            .unwrap()
            .unwrap();
        let figure = figure_refs.iter().find(|r| r.kind == "image").expect("figure reference");
        assert_eq!(figure.path, "wiki/media/history/img-1.png");
        assert!(figure.title.contains("p. 303"), "{}", figure.title);
        let rebuilt = build_source_graph(&project, rel, &llm, false).await.unwrap();
        assert_eq!(rebuilt.status, "updated", "{rebuilt:?}");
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
    fn everyday_words_and_short_aliases_do_not_link_entities() {
        let candidate = |id: i64, name: &str, aliases: &[&str], mentions: i32| LinkCandidate {
            id,
            name: name.to_string(),
            keys: aliases.iter().map(|alias| canonical_key(alias)).chain([canonical_key(name)]).collect(),
            mentions,
        };
        let candidates = || {
            vec![
                candidate(2255, "Off regenerative brake setting", &["OFF setting", "Off"], 2),
                candidate(237, "Ashoka", &[], 22),
                candidate(567, "dharma", &[], 3),
                candidate(674, "Dhamma", &[], 1),
                candidate(9, "Canada", &["CAN"], 5),
                candidate(10, "USA", &["US"], 9),
                candidate(11, "Master Service Agreement", &["MSA"], 9),
                candidate(12, "P (Park)", &["P"], 4),
                candidate(13, "Pulakesin II", &["Pulakeshin II"], 30),
            ]
        };
        let names = |query: &str| pick_linked(query, candidates()).into_iter().map(|(_, name)| name).collect::<Vec<_>>();

        // "of" must not reach the brake setting through its alias "Off", and
        // the longest canonical name must not take the first (boosted) place.
        assert_eq!(names("Ashoka conquest of dharma meaning dhamma-vijaya"), ["Ashoka", "dharma", "Dhamma"]);
        assert!(names("Can you tell us about the king, p. 141?").is_empty());
        // Acronyms still link when written as acronyms.
        assert_eq!(names("What does the MSA say about fees in the USA?"), ["USA", "Master Service Agreement"]);
        assert_eq!(names("Who did Pulakeshin II defeat?"), ["Pulakesin II"]);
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
        let chunk = |i: i32| ChunkText { index: i, hash: format!("h{i}"), heading: String::new(), page: None, content: "x".repeat(2_500) };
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
                evidence: vec![GraphEvidenceRef { source_path: "raw/sources/History.pdf".into(), chunk_index: 3, page: Some(312), quote: String::new(), media_path: None, retired: false, heading: String::new() }],
                superseded_by: None,
                valid_to: None,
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

    /// A new chunker version re-splits passages without making a revision:
    /// no history rows, facts stay open, evidence follows its quote, and the
    /// graph is not re-extracted.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn rechunk_keeps_revision_facts_and_extraction() {
        use crate::commands::source_index::tests::{fake_embedding_config, policy_text};
        use crate::commands::source_index::{index_source, remove_source, set_active_config, SourceIndexConfig};
        use std::sync::atomic::Ordering;
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let (llm_url, calls) = spawn_counting_llm();
        let llm: LlmConfig = serde_json::from_value(serde_json::json!({"provider":"custom","model":"fake-extractor","customEndpoint":llm_url})).unwrap();
        let root = std::env::temp_dir().join(format!("llm-wiki-rechunk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("raw/sources")).unwrap();
        let project = root.to_string_lossy().to_string();
        let rel = "raw/sources/policy.txt";
        std::fs::write(root.join(rel), policy_text("1.0", "1 November 2026", "Rs 1499", "Rs 99")).unwrap();
        index_source(&project, rel, &embedding, false).await.unwrap();
        assert_eq!(build_source_graph(&project, rel, &llm, false).await.unwrap().status, "built");
        let first_calls = calls.load(Ordering::SeqCst);
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let open_facts = |client: crate::commands::source_index::Db, key: String| async move {
            client
                .query_one("SELECT count(*) FROM llmwiki_kg_facts WHERE project_key = $1 AND invalid_at IS NULL", &[&key])
                .await
                .unwrap()
                .get::<_, i64>(0)
        };
        let facts_before = open_facts(client.clone(), key.clone()).await;
        assert!(facts_before > 0);

        // Pretend the passages came from an older chunker: slightly different
        // text, with evidence and extraction state pointing at it.
        client
            .batch_execute(&format!(
                "UPDATE llmwiki_kg_evidence e SET chunk_hash = md5(c.content || ' NOTES') FROM llmwiki_source_chunks c \
                 WHERE c.project_key = e.project_key AND c.source_path = e.source_path AND c.content_hash = e.chunk_hash AND e.project_key = '{key}'; \
                 UPDATE llmwiki_kg_chunks_done d SET chunk_hash = md5(c.content || ' NOTES') FROM llmwiki_source_chunks c \
                 WHERE c.project_key = d.project_key AND c.source_path = d.source_path AND c.content_hash = d.chunk_hash AND d.project_key = '{key}'; \
                 UPDATE llmwiki_source_chunks SET content = content || ' NOTES' WHERE project_key = '{key}'; \
                 UPDATE llmwiki_source_documents SET chunker_version = 1 WHERE project_key = '{key}';"
            ))
            .await
            .unwrap();

        let outcome = index_source(&project, rel, &embedding, false).await.unwrap();
        assert_eq!((outcome.status.as_str(), outcome.revision, outcome.retired, outcome.added), ("indexed", 1, 0, 0), "{outcome:?}");
        let history: i64 = client
            .query_one("SELECT count(*) FROM llmwiki_source_chunks_history WHERE project_key = $1", &[&key])
            .await
            .unwrap()
            .get(0);
        assert_eq!(history, 0, "re-chunking writes no history");
        let stale: i64 = client
            .query_one(
                "SELECT count(*) FROM llmwiki_kg_evidence e WHERE e.project_key = $1 AND NOT EXISTS \
                 (SELECT 1 FROM llmwiki_source_chunks c WHERE c.project_key = e.project_key AND c.source_path = e.source_path AND c.content_hash = e.chunk_hash)",
                &[&key],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(stale, 0, "evidence moved to the new passages");
        let rebuilt = build_source_graph(&project, rel, &llm, false).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), first_calls, "no re-extraction: {rebuilt:?}");
        assert_eq!(open_facts(client.clone(), key.clone()).await, facts_before, "facts stay open");
        let again = index_source(&project, rel, &embedding, false).await.unwrap();
        assert_eq!(again.status, "unchanged");

        remove_source(&project, rel).await.unwrap();
        clear_source_graph(&client, &key, rel).await.ok();
        let _ = std::fs::remove_dir_all(root);
        set_active_config(None);
    }

}

/// After a re-chunk (new chunker version, same document text), move fact
/// evidence from the old passages to the new passage that holds its quote,
/// and mark new passages made of already-extracted text as done, so facts
/// stay open and nothing is re-extracted.
///
/// `old` is (content hash, content) of the passages that were re-split;
/// `current` is (content hash, chunk index, content) of every new passage.
pub(crate) async fn remap_resplit_evidence(
    client: &Client,
    key: &str,
    rel: &str,
    old: &[(String, String)],
    current: &[(String, i32, String)],
) -> Result<(), String> {
    use super::chunk_clean::{coverage, shingles, RECHUNK_SAME_CONTENT};
    let exists: Option<String> = client
        .query_one("SELECT to_regclass('llmwiki_kg_evidence')::text", &[])
        .await
        .map_err(|err| db_error("knowledge graph lookup failed", err))?
        .get(0);
    if exists.is_none() {
        return Ok(());
    }
    let old_hashes: Vec<String> = old.iter().map(|(hash, _)| hash.clone()).collect();
    let old_content: HashMap<&str, &str> = old.iter().map(|(h, c)| (h.as_str(), c.as_str())).collect();
    let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let current_norm: Vec<String> = current.iter().map(|(_, _, content)| normalize(content)).collect();
    let current_shingles: Vec<HashSet<u64>> = current.iter().map(|(_, _, content)| shingles(content)).collect();

    // Best new passage for a quote, falling back to the old passage's text.
    let best_for = |quote: &str, old_text: &str| -> Option<usize> {
        let q = normalize(quote);
        if q.len() >= 12 {
            if let Some(i) = current_norm.iter().position(|c| c.contains(&q)) {
                return Some(i);
            }
        }
        let probe = if quote.split_whitespace().count() >= 5 { quote } else { old_text };
        let mut best: Option<(usize, f64)> = None;
        for (i, pool) in current_shingles.iter().enumerate() {
            let score = coverage(probe, pool);
            if score > best.map(|(_, s)| s).unwrap_or(0.0) {
                best = Some((i, score));
            }
        }
        best.filter(|(_, s)| *s > 0.2).map(|(i, _)| i)
    };

    let rows = client
        .query(
            "SELECT fact_id, chunk_hash, quote FROM llmwiki_kg_evidence \
             WHERE project_key = $1 AND source_path = $2 AND chunk_hash = ANY($3)",
            &[&key, &rel, &old_hashes],
        )
        .await
        .map_err(|err| db_error("evidence lookup failed", err))?;
    let _guard = super::source_index::project_write_lock(&key).await;
    for row in rows {
        let fact_id: i64 = row.get(0);
        let old_hash: String = row.get(1);
        let quote: String = row.get(2);
        let old_text = old_content.get(old_hash.as_str()).copied().unwrap_or("");
        match best_for(&quote, old_text) {
            Some(i) => {
                let (new_hash, new_index, _) = &current[i];
                let moved = client
                    .execute(
                        "UPDATE llmwiki_kg_evidence SET chunk_hash = $5, chunk_index = $6, retired_at = NULL \
                         WHERE fact_id = $1 AND project_key = $2 AND source_path = $3 AND chunk_hash = $4 \
                         AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_evidence o WHERE o.fact_id = $1 AND o.source_path = $3 AND o.chunk_hash = $5)",
                        &[&fact_id, &key, &rel, &old_hash, new_hash, new_index],
                    )
                    .await
                    .map_err(|err| db_error("evidence remap failed", err))?;
                if moved == 0 {
                    client
                        .execute(
                            "DELETE FROM llmwiki_kg_evidence WHERE fact_id = $1 AND project_key = $2 AND source_path = $3 AND chunk_hash = $4",
                            &[&fact_id, &key, &rel, &old_hash],
                        )
                        .await
                        .map_err(|err| db_error("evidence remap failed", err))?;
                }
            }
            None => {
                client
                    .execute(
                        "UPDATE llmwiki_kg_evidence SET retired_at = now() \
                         WHERE fact_id = $1 AND project_key = $2 AND source_path = $3 AND chunk_hash = $4",
                        &[&fact_id, &key, &rel, &old_hash],
                    )
                    .await
                    .map_err(|err| db_error("evidence remap failed", err))?;
            }
        }
    }

    // New passages whose text was already extracted count as done.
    let done = client
        .query(
            "SELECT chunk_hash, model FROM llmwiki_kg_chunks_done WHERE project_key = $1 AND source_path = $2 AND chunk_hash = ANY($3)",
            &[&key, &rel, &old_hashes],
        )
        .await
        .map_err(|err| db_error("extraction state lookup failed", err))?;
    if let Some(model) = done.first().map(|row| row.get::<_, String>(1)) {
        let pool: HashSet<u64> = done
            .iter()
            .filter_map(|row| old_content.get(row.get::<_, String>(0).as_str()).copied())
            .flat_map(shingles)
            .collect();
        let covered: Vec<String> = current
            .iter()
            .filter(|(_, _, content)| coverage(content, &pool) >= RECHUNK_SAME_CONTENT)
            .map(|(hash, _, _)| hash.clone())
            .collect();
        if !covered.is_empty() {
            client
                .execute(
                    "INSERT INTO llmwiki_kg_chunks_done (project_key, source_path, chunk_hash, model) \
                     SELECT $1, $2, h, $4 FROM unnest($3::text[]) h ON CONFLICT DO NOTHING",
                    &[&key, &rel, &covered, &model],
                )
                .await
                .map_err(|err| db_error("extraction state update failed", err))?;
        }
    }
    Ok(())
}
