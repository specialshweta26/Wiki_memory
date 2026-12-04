//! Agent memory: what users and agents tell the assistant, kept per project
//! and scoped by `user_id` / `agent_id` / `run_id` (the same scopes as mem0,
//! so its API shape carries over). Stored in Postgres next to the source
//! index.
//!
//! - Memories are fallible context, never document evidence.
//! - Every change is recorded in `llmwiki_memory_history`. A replaced memory
//!   is closed (`valid_to`, set to when its replacement became true) instead
//!   of deleted. It stays searchable: questions about the past rank it
//!   normally, other searches rank it lower or (`History::Current`) skip it.
//! - Time is kept apart from storage time: `observed_at` is when something
//!   was said, `valid_from` when it became true.
//! - Ranking fuses vector and keyword matches (RRF), then applies a gentle
//!   recency factor from `last_accessed_at` (never to preferences,
//!   procedures or corrections).
//! - Deleting a memory removes its text everywhere (right to erasure). The
//!   history keeps only an event row without content.
//! - Writing with `infer` runs one additive LLM extraction. It sees the most
//!   similar existing memories under small integer ids, so the model cannot
//!   invent ids, and may only ADD or REPLACE.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Client;

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, embed_texts, embedding_usable, project_key, vector_literal, write_lock_for};

const RRF_K: f64 = 60.0;
const DUPLICATE_SIMILARITY: f64 = 0.92;
const MAX_MEMORY_CHARS: usize = 1_000;
const CONTEXT_MEMORIES: i64 = 8;
/// Vector matches below this cosine similarity are not related enough.
const MIN_SIMILARITY: f64 = 0.2;
/// Candidates fetched from each search signal before re-ranking.
const CANDIDATES: i64 = 40;
/// A replaced memory ranks at this share of its score, unless the question
/// asks about the past.
const REPLACED_WEIGHT: f64 = 0.6;
/// Recency: a memory used today ranks up to DECAY_MAX times its score, one
/// idle for months down to DECAY_MIN times (a gentle rerank, never a delete).
const DECAY_MIN: f64 = 0.8;
const DECAY_MAX: f64 = 1.2;
const DECAY_DAYS: f64 = 30.0;
/// Kinds that stay true until replaced; recency never dampens them.
const EVERGREEN_KINDS: &[&str] = &["preference", "procedure", "correction"];
/// Corrections are what the person explicitly fixed: rank them a little higher.
const CORRECTION_BOOST: f64 = 1.1;
/// Memories sharing a name with new messages, added to the extractor's view
/// beyond the most similar ones, so contradictions further away are seen.
const ENTITY_CANDIDATES: i64 = 10;

pub const KINDS: &[&str] = &["fact", "preference", "procedure", "project_context", "correction", "event"];

const SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS llmwiki_memories (
    id              bigserial   PRIMARY KEY,
    tenant_id       text        NOT NULL DEFAULT 'local',
    project_key     text        NOT NULL,
    user_id         text        NOT NULL DEFAULT '',
    agent_id        text        NOT NULL DEFAULT '',
    run_id          text        NOT NULL DEFAULT '',
    kind            text        NOT NULL DEFAULT 'fact',
    origin          text        NOT NULL DEFAULT 'user_stated',
    content         text        NOT NULL,
    quote           text        NOT NULL DEFAULT '',
    session_id      text        NOT NULL DEFAULT '',
    confidence      real        NOT NULL DEFAULT 0.9,
    metadata        jsonb       NOT NULL DEFAULT '{}'::jsonb,
    embedding_model text,
    dims            integer,
    embedding       vector,
    tsv             tsvector GENERATED ALWAYS AS (to_tsvector('simple', content)) STORED,
    created_at      timestamptz NOT NULL DEFAULT now(),
    updated_at      timestamptz NOT NULL DEFAULT now(),
    valid_to        timestamptz,
    expires_at      timestamptz,
    replaced_by     bigint
);
CREATE INDEX IF NOT EXISTS llmwiki_memories_scope ON llmwiki_memories (project_key, user_id, agent_id, run_id) WHERE valid_to IS NULL;
CREATE INDEX IF NOT EXISTS llmwiki_memories_tsv ON llmwiki_memories USING gin (tsv);
CREATE TABLE IF NOT EXISTS llmwiki_memory_history (
    id          bigserial   PRIMARY KEY,
    memory_id   bigint      NOT NULL,
    project_key text        NOT NULL,
    event       text        NOT NULL,
    old_content text,
    new_content text,
    actor       text        NOT NULL DEFAULT '',
    at          timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_memory_history_memory ON llmwiki_memory_history (memory_id, at);
-- Event time, separate from when the row was stored: observed_at is when it
-- was said, valid_from when it became true; valid_to (on replacement) is
-- when it stopped being true. last_accessed_at drives recency ranking.
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS observed_at timestamptz;
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS valid_from timestamptz;
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS last_accessed_at timestamptz;
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS access_count integer NOT NULL DEFAULT 0;
-- Who and what a memory is about (lowercased names), a third ranking signal.
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS entities text[] NOT NULL DEFAULT '{}';
CREATE INDEX IF NOT EXISTS llmwiki_memories_entities ON llmwiki_memories USING gin (entities);
-- active: used in search and prompts; proposed: waiting for the person's
-- approval in the Review tab (inferred memories, when they ask for that).
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS status text NOT NULL DEFAULT 'active';
-- Upstream ids of the messages a memory was extracted from (forget_messages).
ALTER TABLE llmwiki_memories ADD COLUMN IF NOT EXISTS source_ids text[] NOT NULL DEFAULT '{}';
"#;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    use std::sync::{Mutex, OnceLock};
    static READY: OnceLock<Mutex<std::collections::BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    crate::commands::source_index::ensure_once(&client, "memory", SCHEMA_SQL).await.map_err(|err| db("memory schema", err))?;
    if let Ok(mut set) = READY.get_or_init(Default::default).lock() {
        set.insert(id);
    }
    Ok(())
}

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

// ── Types ───────────────────────────────────────────────────────────────

/// Who a memory belongs to. Empty fields mean "not set". Filters match
/// exactly on every field that is set.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryScope {
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub run_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub id: i64,
    pub content: String,
    pub kind: String,
    pub origin: String,
    pub user_id: String,
    pub agent_id: String,
    pub run_id: String,
    pub quote: String,
    pub session_id: String,
    pub confidence: f32,
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
    /// When it was said (the message date; storage time for older rows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    /// When it became true (the event date when the conversation gives one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    /// Set when replaced: when it stopped being true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_accessed_at: Option<String>,
    #[serde(default)]
    pub access_count: i32,
    /// Who and what it is about (lowercased names).
    #[serde(default)]
    pub entities: Vec<String>,
    /// `active`, or `proposed` while waiting for approval.
    #[serde(default = "active_status")]
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

fn active_status() -> String {
    "active".to_string()
}

impl Memory {
    /// Replaced by a newer memory (kept for history and past questions).
    pub fn is_replaced(&self) -> bool {
        self.valid_to.is_some()
    }
}

/// Which memories a search considers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum History {
    /// Current memories, plus replaced ones when the question asks about
    /// the past ("before", "used to", "in 2022").
    #[default]
    Auto,
    /// Current memories only.
    Current,
    /// Current and replaced; replaced ones rank lower unless the question
    /// asks about the past.
    All,
}

impl History {
    /// `includeReplaced` on the API: true = All, false = Current, absent = Auto.
    pub fn from_flag(flag: Option<bool>) -> Self {
        match flag {
            Some(true) => History::All,
            Some(false) => History::Current,
            None => History::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SearchOpts {
    /// Also match by keywords alone (off for the extractor's candidate list).
    keyword: bool,
    history: History,
    /// Record the access of returned memories (recency ranking).
    touch: bool,
    /// Reorder the best candidates with the configured reranker, if any.
    rerank: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMemory {
    pub content: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default, flatten)]
    pub scope: MemoryScope,
    #[serde(default)]
    pub quote: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub metadata: Option<Value>,
    /// RFC 3339 timestamp or YYYY-MM-DD.
    #[serde(default)]
    pub expires_at: Option<String>,
    /// When it was said (any format `parse_when` reads); default now.
    #[serde(default)]
    pub observed_at: Option<String>,
    /// When it became true; default `observed_at`.
    #[serde(default)]
    pub valid_from: Option<String>,
    /// Who and what it is about; the content's own names are always added.
    #[serde(default)]
    pub entities: Vec<String>,
    /// `proposed` to wait for approval; anything else is active.
    #[serde(default)]
    pub status: Option<String>,
    /// Upstream ids of the messages it was extracted from.
    #[serde(default)]
    pub source_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEvent {
    pub id: i64,
    pub memory: String,
    /// ADD, UPDATE (refreshed duplicate), REPLACE (old memory closed), NONE.
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryHistoryEntry {
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_content: Option<String>,
    pub actor: String,
    pub at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    /// The message's id upstream (a Slack ts, an email id), so it and the
    /// memories drawn from it can be forgotten when it is deleted there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

const SELECT_COLUMNS: &str = "id, content, kind, origin, user_id, agent_id, run_id, quote, session_id, confidence, metadata::text, \
     to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(valid_to AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), replaced_by, \
     to_char(COALESCE(observed_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(COALESCE(valid_from, observed_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
     to_char(last_accessed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), access_count, \
     (EXTRACT(EPOCH FROM now() - COALESCE(last_accessed_at, updated_at)) / 86400.0)::float8, entities, status";

/// Column of SELECT_COLUMNS holding days since the memory was last used.
const IDLE_DAYS_COLUMN: usize = 20;

fn row_to_memory(row: &tokio_postgres::Row) -> Memory {
    Memory {
        id: row.get(0),
        content: row.get(1),
        kind: row.get(2),
        origin: row.get(3),
        user_id: row.get(4),
        agent_id: row.get(5),
        run_id: row.get(6),
        quote: row.get(7),
        session_id: row.get(8),
        confidence: row.get(9),
        metadata: serde_json::from_str(row.get::<_, &str>(10)).unwrap_or(Value::Null),
        created_at: row.get(11),
        updated_at: row.get(12),
        valid_to: row.get(13),
        expires_at: row.get(14),
        replaced_by: row.get(15),
        observed_at: row.get(16),
        valid_from: row.get(17),
        last_accessed_at: row.get(18),
        access_count: row.get(19),
        entities: row.get(21),
        status: row.get(22),
        score: None,
    }
}

// ── Entities ────────────────────────────────────────────────────────────

const QUESTION_WORDS: &[&str] = &[
    "What", "When", "Where", "Who", "Whom", "Whose", "Which", "Why", "How", "Did", "Does", "Do", "Is", "Are", "Was",
    "Were", "Has", "Have", "Had", "Would", "Could", "Should", "Can", "Will", "Might", "May", "I", "The", "A", "An",
    "In", "On", "At", "For", "And", "Or", "But", "If", "After", "Before", "Since", "During", "January", "February",
    "March", "April", "June", "July", "August", "September", "October", "November", "December", "Monday",
    "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday",
];

/// Names in a question: capitalised words that are not question words,
/// months or days, in order, without repeats ("Jon", "Gina").
pub fn names(question: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in question.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’')) {
        let word = word.trim_end_matches("'s").trim_end_matches("’s");
        let capital = word.chars().next().is_some_and(|c| c.is_uppercase());
        if capital && word.chars().count() > 1 && !QUESTION_WORDS.contains(&word) && !out.iter().any(|n| n == word) {
            out.push(word.to_string());
        }
    }
    out
}

/// Entity keys of a text for matching: its names, lowercased, without the
/// placeholder speakers "User" and "Assistant".
pub fn entity_keys(text: &str) -> Vec<String> {
    // Capitalised only because they start a sentence, not names.
    const OPENERS: &[&str] = &[
        "always", "never", "please", "remember", "note", "from", "also", "then", "there", "here", "this", "that",
        "these", "those", "my", "our", "your", "their", "his", "her", "its", "it", "we", "they", "he", "she", "you",
        "me", "us", "today", "yesterday", "tomorrow", "yes", "no", "ok", "okay", "thanks", "hi", "hello", "use",
        "keep", "make", "don't", "dont", "let", "since", "until", "when", "what", "where", "who", "why", "how",
    ];
    let mut keys: Vec<String> = Vec::new();
    for name in names(text) {
        let key = name.to_lowercase();
        if key != "user" && key != "assistant" && !OPENERS.contains(&key.as_str()) && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Merge entity lists (extractor's and the text's own), lowercased, at most 12.
fn merge_entities(lists: &[&[String]]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for list in lists {
        for entity in *list {
            let key = entity.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            if !key.is_empty() && key.chars().count() <= 80 && key != "user" && key != "assistant" && !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out.truncate(12);
    out
}

// ── Time ────────────────────────────────────────────────────────────────

/// A point in time from what callers send: unix seconds (or milliseconds),
/// RFC 3339, YYYY-MM-DD, or a written date with an optional time, as in
/// "1:56 pm on 8 May, 2023", "8 May 2023" or "May 8, 2023".
pub fn parse_when(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim().trim_matches(|c| c == '[' || c == ']').trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(n) = value.parse::<i64>() {
        let secs = if n.abs() >= 100_000_000_000 { n / 1000 } else { n };
        return DateTime::from_timestamp(secs, 0);
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(value) {
        return Some(t.with_timezone(&Utc));
    }
    // "1:56 pm on 8 May, 2023": a time, then the date.
    let (time, date) = match value.split_once(" on ") {
        Some((time, date)) => (NaiveTime::parse_from_str(&time.trim().to_uppercase(), "%I:%M %p").ok(), date.trim()),
        None => (None, value),
    };
    let date = date.replace(',', ", ").split_whitespace().collect::<Vec<_>>().join(" ").replace(" ,", ",");
    const FORMATS: &[&str] = &["%Y-%m-%d", "%d %B, %Y", "%d %B %Y", "%d %b, %Y", "%d %b %Y", "%B %d, %Y", "%B %d %Y", "%b %d, %Y", "%b %d %Y"];
    let day = FORMATS.iter().find_map(|f| NaiveDate::parse_from_str(&date, f).ok())?;
    let at = day.and_time(time.unwrap_or(NaiveTime::MIN));
    Some(Utc.from_utc_datetime(&at))
}

/// The date at the start of a message ("[8 May 2023] I went …"), if any.
pub fn leading_date(content: &str) -> Option<DateTime<Utc>> {
    let rest = content.trim_start().strip_prefix('[')?;
    let (inside, _) = rest.split_once(']')?;
    parse_when(inside)
}

/// When a batch of messages was said: the latest leading date among them.
pub fn observed_from_messages(messages: &[ChatMessage]) -> Option<DateTime<Utc>> {
    messages.iter().filter_map(|m| leading_date(&m.content)).max()
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Readable day for prompts: "8 May 2023".
pub fn human_day(iso: &str) -> String {
    parse_when(iso).map(|t| t.format("%-d %B %Y").to_string()).unwrap_or_else(|| iso.chars().take(10).collect())
}

/// Recency multiplier for a memory idle for `idle_days`: DECAY_MAX when
/// just used, falling toward DECAY_MIN. Evergreen kinds are never dampened.
fn recency_factor(kind: &str, idle_days: f64) -> f64 {
    let idle = idle_days.max(0.0);
    let factor = DECAY_MIN + (DECAY_MAX - DECAY_MIN) * (-idle / DECAY_DAYS).exp();
    if EVERGREEN_KINDS.contains(&kind) { factor.max(1.0) } else { factor }
}

/// Whether a question asks about an earlier state of things, so replaced
/// memories count fully: "before", "used to", "previously", a year.
pub fn asks_about_past(question: &str) -> bool {
    let q = format!(" {} ", question.to_lowercase().replace(['?', ',', '.', '!'], " "));
    const CUES: &[&str] = &[
        " before ", " previously ", " previous ", " used to ", " formerly ", " former ", " earlier ", " originally ",
        " at first ", " in the past ", " back then ", " back in ", " no longer ", " anymore ", " any more ", " old ",
        " change ", " changed ", " changes ", " switch ", " switched ", " moved from ", " until ", " history ",
    ];
    if CUES.iter().any(|cue| q.contains(cue)) {
        return true;
    }
    // A year: "in 2022", "2019".
    q.split_whitespace().any(|w| w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()) && (w.starts_with("19") || w.starts_with("20")))
}

fn normalize_kind(kind: Option<&str>) -> String {
    let kind = kind.unwrap_or("fact").trim().to_ascii_lowercase().replace([' ', '-'], "_");
    if KINDS.contains(&kind.as_str()) { kind } else { "fact".to_string() }
}

fn clean_content(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_MEMORY_CHARS).collect()
}

/// Comparison key for exact duplicates: lowercase words only.
fn canonical(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Scope filter appended to a WHERE clause; parameters start at `$first`.
/// The ids of the messages a memory was most likely drawn from, by the
/// words it shares with each, so forgetting one message (`forget_messages`)
/// removes what came from it and not the rest of the batch. With no
/// telling sign, every message id in the batch (forget errs on removing).
fn attribute_sources(memory: &str, messages: &[ChatMessage]) -> Vec<String> {
    const COMMON: &[&str] = &["the", "and", "for", "with", "that", "this", "user", "users", "assistant", "has", "have", "was", "were", "are", "his", "her", "their", "they", "them", "from", "about", "said", "will", "would", "into", "just", "not", "but", "you", "your", "our", "its"];
    let words = |text: &str| -> HashSet<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .map(str::to_lowercase)
            .filter(|w| w.chars().count() >= 3 && !COMMON.contains(&w.as_str()))
            .collect()
    };
    let target = words(memory);
    let scored: Vec<(&String, usize)> = messages.iter().filter_map(|m| m.id.as_ref().map(|id| (id, words(&m.content).intersection(&target).count()))).collect();
    let best = scored.iter().map(|(_, n)| *n).max().unwrap_or(0);
    let mut ids: Vec<String> = if best == 0 {
        scored.iter().map(|(id, _)| (*id).clone()).collect()
    } else {
        scored.iter().filter(|(_, n)| *n * 2 >= best && *n > 0).map(|(id, _)| (*id).clone()).collect()
    };
    ids.dedup();
    ids
}

pub(crate) fn scope_filter(scope: &MemoryScope, first: usize, params: &mut Vec<String>) -> String {
    let mut sql = String::new();
    for (column, value) in [("user_id", &scope.user_id), ("agent_id", &scope.agent_id), ("run_id", &scope.run_id)] {
        if !value.trim().is_empty() {
            params.push(value.trim().to_string());
            sql.push_str(&format!(" AND {column} = ${}", first + params.len() - 1));
        }
    }
    sql
}

fn parse_expiry(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let date_only = value.len() == 10 && value.as_bytes()[4] == b'-' && value.as_bytes()[7] == b'-';
    let valid = date_only || chrono::DateTime::parse_from_rfc3339(value).is_ok();
    if !valid {
        return Err(format!("expiresAt must be YYYY-MM-DD or an RFC 3339 time, got {value}"));
    }
    Ok(Some(if date_only { format!("{value}T23:59:59Z") } else { value.to_string() }))
}

/// Default lifetime per kind, opt-in: `LLM_WIKI_MEMORY_TTL={"project_context": 180, "event": 365}`
/// (days). Kinds not listed, and every kind when unset, never expire by default.
fn memory_ttl_days() -> &'static HashMap<String, i64> {
    static TTL: std::sync::OnceLock<HashMap<String, i64>> = std::sync::OnceLock::new();
    TTL.get_or_init(|| parse_ttl(std::env::var("LLM_WIKI_MEMORY_TTL").ok().as_deref()))
}

fn parse_ttl(raw: Option<&str>) -> HashMap<String, i64> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else { return HashMap::new() };
    match serde_json::from_str::<HashMap<String, i64>>(raw) {
        Ok(map) => map.into_iter().filter(|(kind, days)| KINDS.contains(&kind.as_str()) && *days > 0).collect(),
        Err(err) => {
            eprintln!("[Memory] LLM_WIKI_MEMORY_TTL ignored: {err}");
            HashMap::new()
        }
    }
}

/// When a new memory of `kind` expires by default (RFC 3339), if configured.
fn default_expiry(kind: &str) -> Option<String> {
    let days = *memory_ttl_days().get(kind)?;
    Some(rfc3339(Utc::now() + chrono::Duration::days(days)))
}

async fn record(client: &Client, key: &str, memory_id: i64, event: &str, old: Option<&str>, new: Option<&str>, actor: &str) -> Result<(), String> {
    client
        .execute(
            "INSERT INTO llmwiki_memory_history (memory_id, project_key, event, old_content, new_content, actor) VALUES ($1,$2,$3,$4,$5,$6)",
            &[&memory_id, &key, &event, &old, &new, &actor],
        )
        .await
        .map_err(|err| db("memory history", err))?;
    Ok(())
}

async fn embed_one(text: &str, embedding: Option<&SearchEmbeddingConfig>) -> Option<(String, i32, String)> {
    let cfg = embedding.filter(|cfg| embedding_usable(cfg))?;
    match embed_texts(&[text.to_string()], cfg).await {
        Ok(mut vectors) if !vectors.is_empty() && !vectors[0].is_empty() => {
            let vector = vectors.remove(0);
            Some((cfg.model.trim().to_string(), vector.len() as i32, vector_literal(&vector)))
        }
        Ok(_) => None,
        Err(err) => {
            eprintln!("[Memory] embedding skipped: {err}");
            None
        }
    }
}

// ── Write ───────────────────────────────────────────────────────────────

/// Store one memory as given (no LLM). An existing active memory in the
/// same scope with the same words, or embedding similarity ≥ 0.92, is
/// refreshed instead of duplicated.
pub async fn add_memory(project_path: &str, input: NewMemory, embedding: Option<&SearchEmbeddingConfig>) -> Result<MemoryEvent, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    add_with_client(&client, &key, input, embedding).await
}

async fn add_with_client(client: &Client, key: &str, input: NewMemory, embedding: Option<&SearchEmbeddingConfig>) -> Result<MemoryEvent, String> {
    let content = clean_content(&input.content);
    if content.is_empty() {
        return Err("memory content is empty".to_string());
    }
    let expires_at = parse_expiry(input.expires_at.as_deref())?;
    let kind = normalize_kind(input.kind.as_deref());
    let origin = match input.origin.as_deref() {
        Some("agent_inferred") => "agent_inferred",
        _ => "user_stated",
    };
    let confidence: f32 = if origin == "user_stated" { 0.9 } else { 0.6 };
    let observed_at = input.observed_at.as_deref().and_then(parse_when).map(rfc3339);
    let valid_from = input.valid_from.as_deref().and_then(parse_when).map(rfc3339).or_else(|| observed_at.clone());
    let entities = merge_entities(&[&input.entities, &entity_keys(&content)]);
    let status = if input.status.as_deref() == Some("proposed") { "proposed" } else { "active" };
    let expires_at = expires_at.or_else(|| default_expiry(&kind));
    let vector = embed_one(&content, embedding).await;

    if let Some(existing) = find_duplicate(client, key, &input.scope, &content, vector.as_ref()).await? {
        client
            .execute(
                "UPDATE llmwiki_memories SET updated_at = now(), \
                 entities = ARRAY(SELECT DISTINCT e FROM unnest(entities || $2::text[]) AS e) WHERE id = $1",
                &[&existing.0, &entities],
            )
            .await
            .map_err(|err| db("memory refresh", err))?;
        record(client, key, existing.0, "CONFIRM", None, None, origin).await?;
        // Saying it outright approves a pending proposal of the same thing.
        if status == "active" {
            let promoted = client
                .execute(
                    "UPDATE llmwiki_memories SET status = 'active', updated_at = now() WHERE id = $1 AND status = 'proposed'",
                    &[&existing.0],
                )
                .await
                .map_err(|err| db("memory promote", err))?;
            if promoted > 0 {
                record(client, key, existing.0, "APPROVE", None, None, origin).await?;
            }
        }
        return Ok(MemoryEvent { id: existing.0, memory: existing.1, event: "UPDATE".to_string(), previous: None });
    }

    let metadata = input.metadata.unwrap_or_else(|| Value::Object(Default::default())).to_string();
    let (model, dims, literal) = match vector {
        Some((model, dims, literal)) => (Some(model), Some(dims), Some(literal)),
        None => (None, None, None),
    };
    let row = client
        .query_one(
            "INSERT INTO llmwiki_memories (project_key, user_id, agent_id, run_id, kind, origin, content, quote, session_id, confidence, metadata, \
             embedding_model, dims, embedding, expires_at, observed_at, valid_from, entities, status, source_ids) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11::text::jsonb,$12,$13,$14::text::vector,$15::text::timestamptz, \
             COALESCE($16::text::timestamptz, now()), COALESCE($17::text::timestamptz, $16::text::timestamptz, now()), $18, $19, $20) RETURNING id",
            &[
                &key,
                &input.scope.user_id.trim(),
                &input.scope.agent_id.trim(),
                &input.scope.run_id.trim(),
                &kind,
                &origin,
                &content,
                &input.quote.chars().take(500).collect::<String>(),
                &input.session_id,
                &confidence,
                &metadata,
                &model,
                &dims,
                &literal,
                &expires_at,
                &observed_at,
                &valid_from,
                &entities,
                &status,
                &input.source_ids,
            ],
        )
        .await
        .map_err(|err| db("memory insert", err))?;
    let id: i64 = row.get(0);
    let event = if status == "proposed" { "PROPOSE" } else { "ADD" };
    record(client, key, id, event, None, Some(&content), origin).await?;
    Ok(MemoryEvent { id, memory: content, event: event.to_string(), previous: None })
}

async fn find_duplicate(
    client: &Client,
    key: &str,
    scope: &MemoryScope,
    content: &str,
    vector: Option<&(String, i32, String)>,
) -> Result<Option<(i64, String)>, String> {
    let mut params: Vec<String> = Vec::new();
    let sql = format!(
        "SELECT id, content FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status IN ('active', 'proposed') \
         AND user_id = {u} AND agent_id = {a} AND run_id = {r}",
        u = exact_or_empty(scope.user_id.trim(), &mut params, 2),
        a = exact_or_empty(scope.agent_id.trim(), &mut params, 2),
        r = exact_or_empty(scope.run_id.trim(), &mut params, 2),
    );
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory duplicate check", err))?;
    let wanted = canonical(content);
    if let Some(row) = rows.iter().find(|row| canonical(row.get::<_, &str>(1)) == wanted) {
        return Ok(Some((row.get(0), row.get(1))));
    }
    let Some((model, dims, literal)) = vector else { return Ok(None) };
    let ids: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let best = client
        .query_opt(
            "SELECT id, content, 1 - (embedding::text::vector <=> $4::text::vector) FROM llmwiki_memories \
             WHERE id = ANY($1) AND embedding_model = $2 AND dims = $3 ORDER BY embedding::text::vector <=> $4::text::vector LIMIT 1",
            &[&ids, model, dims, literal],
        )
        .await
        .map_err(|err| db("memory similarity", err))?;
    Ok(best.filter(|row| row.get::<_, f64>(2) >= DUPLICATE_SIMILARITY).map(|row| (row.get(0), row.get(1))))
}

/// Scope column must equal the given value, or be empty when none is given,
/// so a user-level memory is not a duplicate of a run-level one.
fn exact_or_empty(value: &str, params: &mut Vec<String>, first: usize) -> String {
    if value.is_empty() {
        "''".to_string()
    } else {
        params.push(value.to_string());
        format!("${}", first + params.len() - 1)
    }
}

/// Close a memory and point it at its replacement (kept in history and
/// still searchable). It stopped being true when the replacement became
/// true, and never before it started.
async fn close_memory(client: &Client, key: &str, old_id: i64, new_id: Option<i64>, actor: &str) -> Result<Option<String>, String> {
    let row = client
        .query_opt(
            "UPDATE llmwiki_memories SET valid_to = GREATEST(COALESCE(valid_from, observed_at, created_at), \
             COALESCE((SELECT n.valid_from FROM llmwiki_memories n WHERE n.id = $3), now())), replaced_by = $3, updated_at = now() \
             WHERE id = $1 AND project_key = $2 AND valid_to IS NULL RETURNING content",
            &[&old_id, &key, &new_id],
        )
        .await
        .map_err(|err| db("memory close", err))?;
    let old = row.map(|r| r.get::<_, String>(0));
    if let Some(old) = &old {
        record(client, key, old_id, "REPLACE", Some(old), None, actor).await?;
    }
    Ok(old)
}

// ── LLM extraction ──────────────────────────────────────────────────────

const EXTRACTION_SYSTEM: &str = "You maintain long-term memory. From the conversation, extract durable facts worth remembering about the people in it: who they are, their work, relationships, preferences, plans, the events they take part in, corrections and instructions. Rules:\n\
- One atomic statement per memory, in the third person. When the conversation names the people, use their names (\"Caroline joined a support group\"); otherwise write \"User\" for the person talking to the assistant (\"User prefers page citations\").\n\
- A message may start with a date in brackets: the day it was said. Give every event an absolute date: resolve \"yesterday\", \"last week\" or \"next month\" against that day and write the date in the memory (\"Caroline went to an LGBTQ support group on 7 May 2023\"). Never write a relative date.\n\
- Only what the conversation states or the person confirms. Never invent.\n\
- Learn only from what the people say. The assistant's replies are context for understanding them, never a source of facts, preferences or habits about the people.\n\
- Skip greetings, small talk, one-off questions, and facts that are only document content the assistant looked up.\n\
- kind is one of: fact, preference, procedure, project_context, correction, event.\n\
- date: when the event happened or the fact became true, as YYYY-MM-DD, when the conversation tells you (resolved as above). Omit it otherwise.\n\
- entities: the people, places, organisations and things the memory is about, as named (\"Caroline\", \"Acme\", \"Boston marathon\").\n\
- Set \"replaces\" to an existing memory's number only when the new memory makes it no longer true (a changed job, home, plan, relationship or preference). A new fact about the same people that leaves the old one true is a separate memory without \"replaces\".\n\
- If nothing is worth remembering, return {\"memories\": []}.\n\
Reply with JSON only: {\"memories\": [{\"text\": \"...\", \"kind\": \"event\", \"date\": \"2023-05-07\", \"entities\": [\"Caroline\"], \"replaces\": 2}]}";

#[derive(Debug, Clone, Deserialize, PartialEq)]
struct Extracted {
    text: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    replaces: Option<i64>,
    /// When it happened or became true (YYYY-MM-DD); unreadable dates are dropped.
    #[serde(default)]
    date: Option<String>,
    /// Who and what it is about.
    #[serde(default)]
    entities: Vec<String>,
}

fn extraction_prompt(messages: &[ChatMessage], existing: &[(i64, String)]) -> String {
    let mut prompt = String::from("Existing memories (number: text):\n");
    if existing.is_empty() {
        prompt.push_str("(none)\n");
    }
    for (number, (_, text)) in existing.iter().enumerate() {
        prompt.push_str(&format!("{}: {}\n", number + 1, text));
    }
    prompt.push_str("\nConversation:\n");
    for message in messages {
        let content: String = message.content.chars().take(4_000).collect();
        prompt.push_str(&format!("{}: {}\n", message.role, content));
    }
    prompt
}

fn parse_extracted(raw: &str, existing_count: usize) -> Result<Vec<Extracted>, String> {
    let start = raw.find('{').ok_or("no JSON object in reply")?;
    let end = raw.rfind('}').ok_or("no JSON object in reply")?;
    let value: Value = serde_json::from_str(&raw[start..=end]).map_err(|err| format!("invalid JSON: {err}"))?;
    let items: Vec<Extracted> = serde_json::from_value(value.get("memories").cloned().unwrap_or(Value::Array(vec![])))
        .map_err(|err| format!("invalid memories: {err}"))?;
    Ok(items
        .into_iter()
        .filter(|m| !m.text.trim().is_empty())
        .map(|mut m| {
            // Numbers outside the list are ignored rather than trusted.
            if m.replaces.is_some_and(|n| n < 1 || n as usize > existing_count) {
                m.replaces = None;
            }
            m.date = m.date.as_deref().and_then(parse_when).map(rfc3339);
            m
        })
        .collect())
}

/// Extract memories from messages with the LLM and store them. Existing
/// memories that the new ones replace are closed, with history. When the
/// messages were said comes from a leading "[date]" on them, else now.
pub async fn add_from_messages(
    project_path: &str,
    messages: &[ChatMessage],
    scope: &MemoryScope,
    session_id: &str,
    llm: &LlmConfig,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<MemoryEvent>, String> {
    add_from_messages_at(project_path, messages, scope, session_id, None, llm, embedding).await
}

/// `add_from_messages` with when the messages were said (`observed_at`, any
/// format `parse_when` reads). Without it, a leading "[date]" on the
/// messages is used, else now.
pub async fn add_from_messages_at(
    project_path: &str,
    messages: &[ChatMessage],
    scope: &MemoryScope,
    session_id: &str,
    observed_at: Option<&str>,
    llm: &LlmConfig,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<MemoryEvent>, String> {
    add_from_messages_opts(project_path, messages, scope, session_id, observed_at, false, llm, embedding).await
}

/// `add_from_messages_at`; with `propose`, extracted memories wait for the
/// person's approval (status `proposed`, event PROPOSE) and a replacement
/// takes effect only when approved.
#[allow(clippy::too_many_arguments)]
pub async fn add_from_messages_opts(
    project_path: &str,
    messages: &[ChatMessage],
    scope: &MemoryScope,
    session_id: &str,
    observed_at: Option<&str>,
    propose: bool,
    llm: &LlmConfig,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<MemoryEvent>, String> {
    if messages.is_empty() {
        return Ok(Vec::new());
    }
    let observed = observed_at.and_then(parse_when).or_else(|| observed_from_messages(messages)).map(rfc3339);
    // The messages as written stay searchable next to what is extracted.
    if let Err(err) = crate::commands::conversation::record(project_path, messages, scope, session_id, observed.as_deref(), embedding).await {
        eprintln!("[Memory] keeping the conversation failed: {err}");
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let joined = messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n");
    let opts = SearchOpts { keyword: false, history: History::Current, touch: false, ..Default::default() };
    let similar = search_with_client(&client, &key, &joined, scope, 10, embedding, opts).await?;
    let mut existing: Vec<(i64, String)> = similar.into_iter().map(|m| (m.id, m.content)).collect();
    // Also what is known about the people and things named, so a
    // contradiction with a less similar memory is still seen.
    for (id, content) in entity_memories(&client, &key, scope, &entity_keys(&joined), ENTITY_CANDIDATES).await? {
        if !existing.iter().any(|(e, _)| *e == id) {
            existing.push((id, content));
        }
    }
    let llm_client = LlmClient::new(llm.clone())?;
    let raw = llm_client.generate_text(EXTRACTION_SYSTEM, &extraction_prompt(messages, &existing), &[]).await?;
    let extracted = parse_extracted(&raw, existing.len())?;
    let quote: String = messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.content.chars().take(300).collect())
        .unwrap_or_default();
    let mut events = Vec::new();
    for item in extracted {
        let source_ids = attribute_sources(&item.text, messages);
        let event = add_with_client(
            &client,
            &key,
            NewMemory {
                content: item.text,
                kind: item.kind,
                origin: Some("agent_inferred".to_string()),
                scope: scope.clone(),
                quote: quote.clone(),
                session_id: session_id.to_string(),
                observed_at: observed.clone(),
                valid_from: plausible_event_date(item.date, observed.as_deref(), &joined),
                entities: item.entities,
                status: propose.then(|| "proposed".to_string()),
                source_ids,
                metadata: match (propose, item.replaces) {
                    // Remembered so approval can close the memory it replaces.
                    (true, Some(number)) => Some(serde_json::json!({ "replaces": existing[number as usize - 1].0 })),
                    _ => None,
                },
                ..Default::default()
            },
            embedding,
        )
        .await?;
        let mut event = event;
        if let Some(number) = item.replaces.filter(|_| !propose) {
            let (old_id, _) = &existing[number as usize - 1];
            if *old_id != event.id {
                if let Some(previous) = close_memory(&client, &key, *old_id, Some(event.id), "agent_inferred").await? {
                    event.event = "REPLACE".to_string();
                    event.previous = Some(previous);
                }
            }
        }
        events.push(event);
    }
    Ok(events)
}

// ── Proposals ───────────────────────────────────────────────────────────

/// Memories waiting for approval in scope, newest first.
pub async fn list_proposals(project_path: &str, scope: &MemoryScope, limit: i64) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let limit = limit.clamp(1, 1_000);
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1 AND status = 'proposed'{filter} \
         ORDER BY created_at DESC LIMIT {limit}"
    );
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory proposals", err))?;
    Ok(rows.iter().map(row_to_memory).collect())
}

/// Approve a proposed memory (optionally with edited text): it becomes
/// active, and the memory it was proposed to replace is closed.
pub async fn approve_memory(
    project_path: &str,
    id: i64,
    content: Option<&str>,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Memory, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let proposal = get_memory(project_path, id).await?.filter(|m| m.status == "proposed").ok_or_else(|| format!("No proposal {id}"))?;
    if let Some(text) = content.map(clean_content).filter(|t| !t.is_empty() && *t != proposal.content) {
        update_memory(project_path, id, &text, embedding).await?;
    }
    client
        .execute("UPDATE llmwiki_memories SET status = 'active', updated_at = now() WHERE id = $1 AND project_key = $2", &[&id, &key])
        .await
        .map_err(|err| db("memory approve", err))?;
    record(&client, &key, id, "APPROVE", None, None, "user").await?;
    if let Some(old) = proposal.metadata.get("replaces").and_then(Value::as_i64).filter(|old| *old != id) {
        close_memory(&client, &key, old, Some(id), "user").await?;
    }
    get_memory(project_path, id).await?.ok_or_else(|| format!("Unknown memory: {id}"))
}

/// Forget messages deleted upstream: the kept messages with those ids and
/// every memory extracted from them (text erased from history too).
/// Returns (messages removed, memories removed).
pub async fn forget_messages(project_path: &str, scope: &MemoryScope, ids: &[String]) -> Result<(u64, u64), String> {
    let ids: Vec<String> = ids.iter().map(|i| i.trim().to_string()).filter(|i| !i.is_empty()).collect();
    if ids.is_empty() {
        return Ok((0, 0));
    }
    let messages = crate::commands::conversation::delete_by_external_ids(project_path, scope, &ids).await?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let n = params.len() + 2;
    let sql = format!("SELECT id FROM llmwiki_memories WHERE project_key = $1{filter} AND source_ids && ${n}::text[]");
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    refs.push(&ids);
    let found: Vec<i64> = client
        .query(sql.as_str(), &refs)
        .await
        .map_err(|err| db("memory forget lookup", err))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    let mut memories = 0;
    for id in found {
        if delete_memory(project_path, id).await? {
            memories += 1;
        }
    }
    Ok((messages, memories))
}

/// Reject a proposed memory: it is deleted, with its text erased.
pub async fn reject_memory(project_path: &str, id: i64) -> Result<bool, String> {
    match get_memory(project_path, id).await? {
        Some(m) if m.status == "proposed" => delete_memory(project_path, id).await,
        _ => Err(format!("No proposal {id}")),
    }
}

// ── Read ────────────────────────────────────────────────────────────────

/// Unexpired memories in scope, ranked by vector + keyword (RRF) and
/// recency. Replaced memories join when the question asks about the past
/// (`History::Auto`). Without a usable embedding, keyword only.
#[cfg_attr(not(test), allow(dead_code))]
pub async fn search_memories(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<Memory>, String> {
    search_memories_with(project_path, query, scope, limit, embedding, History::Auto).await
}

/// `search_memories` choosing which memories count (`History`).
pub async fn search_memories_with(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    history: History,
) -> Result<Vec<Memory>, String> {
    search_memories_opts(project_path, query, scope, limit, embedding, history, false).await
}

/// `search_memories_with`, optionally reordered by the configured reranker.
pub async fn search_memories_opts(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    history: History,
    rerank: bool,
) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let opts = SearchOpts { keyword: true, history, touch: true, rerank };
    search_with_client(&client, &project_key(project_path), query, scope, limit, embedding, opts).await
}

async fn search_with_client(
    client: &Client,
    key: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    opts: SearchOpts,
) -> Result<Vec<Memory>, String> {
    let limit = limit.clamp(1, 100);
    let past = asks_about_past(query);
    let with_replaced = match opts.history {
        History::Current => false,
        History::Auto => past,
        History::All => true,
    };
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let current = if with_replaced { "" } else { " AND valid_to IS NULL" };
    let base = format!("project_key = $1 AND status = 'active'{current} AND (expires_at IS NULL OR expires_at > now()){filter}");
    let mut fused: BTreeMap<i64, f64> = BTreeMap::new();
    let vector = embed_one(query, embedding).await;
    if let Some((model, dims, literal)) = vector.as_ref() {
        let n = params.len();
        let sql = format!(
            "SELECT id FROM llmwiki_memories WHERE {base} AND embedding_model = ${} AND dims = ${} \
             AND 1 - (embedding::text::vector <=> ${n4}::text::vector) >= {MIN_SIMILARITY} \
             ORDER BY embedding::text::vector <=> ${n4}::text::vector LIMIT {CANDIDATES}",
            n + 2, n + 3, n4 = n + 4
        );
        let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
        for p in &params {
            refs.push(p);
        }
        refs.push(model);
        refs.push(dims);
        refs.push(literal);
        let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory vector search", err))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    if opts.keyword || vector.is_none() {
        if let Some(tsquery) = crate::commands::source_index::build_tsquery(query) {
            let n = params.len();
            let sql = format!(
                "SELECT id FROM llmwiki_memories, to_tsquery('simple', ${}) q WHERE {base} AND tsv @@ q \
                 ORDER BY ts_rank_cd(tsv, q) DESC LIMIT {CANDIDATES}",
                n + 2
            );
            let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
            for p in &params {
                refs.push(p);
            }
            refs.push(&tsquery);
            let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory keyword search", err))?;
            for (rank, row) in rows.iter().enumerate() {
                *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            }
        }
    }
    // Third signal: memories about the people and things the query names.
    let names = entity_keys(query);
    if !names.is_empty() {
        let n = params.len();
        let sql = format!(
            "SELECT id FROM llmwiki_memories WHERE {base} AND entities && ${n2}::text[] \
             ORDER BY cardinality(ARRAY(SELECT unnest(entities) INTERSECT SELECT unnest(${n2}::text[]))) DESC, updated_at DESC \
             LIMIT {CANDIDATES}",
            n2 = n + 2
        );
        let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
        for p in &params {
            refs.push(p);
        }
        refs.push(&names);
        let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory entity search", err))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    if fused.is_empty() {
        return Ok(Vec::new());
    }
    // Re-rank every candidate before cutting to `limit`: relevance (RRF)
    // times recency, and replaced memories lower unless the past is asked.
    let ids: Vec<i64> = fused.keys().copied().collect();
    let rows = client
        .query(&format!("SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE id = ANY($1)"), &[&ids])
        .await
        .map_err(|err| db("memory fetch", err))?;
    let mut out: Vec<Memory> = rows
        .iter()
        .map(|row| {
            let mut memory = row_to_memory(row);
            let relevance = fused.get(&memory.id).copied().unwrap_or(0.0);
            let idle_days: f64 = row.get(IDLE_DAYS_COLUMN);
            memory.score = Some(final_score(relevance, &memory.kind, memory.confidence, idle_days, memory.is_replaced(), past));
            memory
        })
        .collect();
    out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    if opts.rerank {
        rerank_memories(query, &mut out).await;
    }
    out.truncate(limit as usize);
    if opts.touch && !out.is_empty() {
        let used: Vec<i64> = out.iter().map(|m| m.id).collect();
        // Recency only; a failed stamp must not fail the search.
        if let Err(err) = client
            .execute(
                "UPDATE llmwiki_memories SET last_accessed_at = now(), access_count = access_count + 1 WHERE id = ANY($1)",
                &[&used],
            )
            .await
        {
            eprintln!("[Memory] access stamp failed: {err}");
        }
    }
    Ok(out)
}

/// Ranking score: relevance (RRF) × recency × trust, × REPLACED_WEIGHT for a
/// replaced memory unless the question asks about the past.
fn final_score(relevance: f64, kind: &str, confidence: f32, idle_days: f64, replaced: bool, past: bool) -> f64 {
    let weight = if replaced && !past { REPLACED_WEIGHT } else { 1.0 };
    relevance * recency_factor(kind, idle_days) * trust_factor(kind, confidence) * weight
}

/// Stated memories (confidence 0.9) rank a little above inferred ones (0.6):
/// 1.08× and 1.02×. Corrections, which the person made on purpose, ×1.1 more.
fn trust_factor(kind: &str, confidence: f32) -> f64 {
    let base = 0.9 + 0.2 * f64::from(confidence.clamp(0.0, 1.0));
    if kind == "correction" { base * CORRECTION_BOOST } else { base }
}

/// Reorder the best candidates with the configured reranker (a cross-encoder
/// reads query and memory together). Scores are blended, not replaced: the
/// reranker's top item gains up to 2×, so the order follows it while scores
/// stay comparable. No reranker, or an error, leaves the order unchanged.
async fn rerank_memories(query: &str, memories: &mut Vec<Memory>) {
    let Some(cfg) = crate::commands::source_index::active_config().and_then(|c| c.reranker).filter(|r| r.usable()) else {
        return;
    };
    let take = memories.len().min(crate::commands::rerank::RERANK_CANDIDATES);
    if take < 2 {
        return;
    }
    let documents: Vec<String> = memories[..take].iter().map(|m| m.content.clone()).collect();
    match crate::commands::rerank::rerank(&cfg, query, &documents).await {
        Ok(order) => {
            for (rank, index) in order.iter().enumerate() {
                if let Some(memory) = memories.get_mut(*index) {
                    let boost = 1.0 + (take - rank.min(take)) as f64 / take as f64;
                    memory.score = memory.score.map(|s| s * boost);
                }
            }
            memories.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
        }
        Err(err) => eprintln!("[Memory] rerank skipped: {err}"),
    }
}

/// Current memories in scope about any of `names`, newest first.
async fn entity_memories(client: &Client, key: &str, scope: &MemoryScope, names: &[String], limit: i64) -> Result<Vec<(i64, String)>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let names: Vec<String> = names.to_vec();
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let n2 = params.len() + 2;
    let sql = format!(
        "SELECT id, content FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
         AND (expires_at IS NULL OR expires_at > now()){filter} AND entities && ${n2}::text[] ORDER BY updated_at DESC LIMIT {limit}"
    );
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    refs.push(&names);
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory entity lookup", err))?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

/// Memories in scope, newest first. `include_closed` adds replaced ones.
pub async fn list_memories(project_path: &str, scope: &MemoryScope, limit: i64, include_closed: bool) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let closed = if include_closed { " AND status = 'active'" } else { " AND valid_to IS NULL AND status = 'active'" };
    let n = params.len();
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1{closed}{filter} ORDER BY updated_at DESC LIMIT ${}",
        n + 2
    );
    let limit = limit.clamp(1, 1_000);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    refs.push(&limit);
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("memory list", err))?;
    Ok(rows.iter().map(row_to_memory).collect())
}

pub async fn get_memory(project_path: &str, id: i64) -> Result<Option<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let row = client
        .query_opt(
            &format!("SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE id = $1 AND project_key = $2"),
            &[&id, &project_key(project_path)],
        )
        .await
        .map_err(|err| db("memory get", err))?;
    Ok(row.as_ref().map(row_to_memory))
}

/// Edit a memory's text in place (history keeps the old text).
pub async fn update_memory(project_path: &str, id: i64, content: &str, embedding: Option<&SearchEmbeddingConfig>) -> Result<Memory, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let content = clean_content(content);
    if content.is_empty() {
        return Err("memory content is empty".to_string());
    }
    let vector = embed_one(&content, embedding).await;
    let (model, dims, literal) = match vector {
        Some((m, d, l)) => (Some(m), Some(d), Some(l)),
        None => (None, None, None),
    };
    let _guard = write_lock_for(&key).lock_owned().await;
    let old = client
        .query_opt("SELECT content FROM llmwiki_memories WHERE id = $1 AND project_key = $2", &[&id, &key])
        .await
        .map_err(|err| db("memory lookup", err))?
        .map(|r| r.get::<_, String>(0))
        .ok_or_else(|| format!("Unknown memory: {id}"))?;
    client
        .execute(
            "UPDATE llmwiki_memories SET content = $3, embedding_model = $4, dims = $5, embedding = $6::text::vector, \
             origin = 'user_stated', confidence = 0.9, updated_at = now() WHERE id = $1 AND project_key = $2",
            &[&id, &key, &content, &model, &dims, &literal],
        )
        .await
        .map_err(|err| db("memory update", err))?;
    record(&client, &key, id, "UPDATE", Some(&old), Some(&content), "user").await?;
    drop(_guard);
    get_memory(project_path, id).await?.ok_or_else(|| format!("Unknown memory: {id}"))
}

/// Delete a memory for good: its text is erased from the table and from
/// history; a content-free DELETE event remains.
pub async fn delete_memory(project_path: &str, id: i64) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let deleted = client
        .execute("DELETE FROM llmwiki_memories WHERE id = $1 AND project_key = $2", &[&id, &key])
        .await
        .map_err(|err| db("memory delete", err))?;
    if deleted > 0 {
        client
            .execute(
                "UPDATE llmwiki_memory_history SET old_content = NULL, new_content = NULL WHERE memory_id = $1 AND project_key = $2",
                &[&id, &key],
            )
            .await
            .map_err(|err| db("memory history erase", err))?;
        record(&client, &key, id, "DELETE", None, None, "user").await?;
    }
    Ok(deleted > 0)
}

/// Delete every memory in scope (all of the project when the scope is empty).
pub async fn delete_all(project_path: &str, scope: &MemoryScope) -> Result<u64, String> {
    crate::commands::conversation::delete_all(project_path, scope).await?;
    crate::commands::memory_profile::delete_profiles(project_path, scope).await?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let ids: Vec<i64> = client
        .query(format!("DELETE FROM llmwiki_memories WHERE project_key = $1{filter} RETURNING id").as_str(), &refs)
        .await
        .map_err(|err| db("memory delete all", err))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    if !ids.is_empty() {
        client
            .execute("DELETE FROM llmwiki_memory_history WHERE project_key = $1 AND memory_id = ANY($2)", &[&key, &ids])
            .await
            .map_err(|err| db("memory history erase", err))?;
    }
    Ok(ids.len() as u64)
}

pub async fn memory_history(project_path: &str, id: i64) -> Result<Vec<MemoryHistoryEntry>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(
            "SELECT event, old_content, new_content, actor, to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_memory_history WHERE memory_id = $1 AND project_key = $2 ORDER BY at, id",
            &[&id, &project_key(project_path)],
        )
        .await
        .map_err(|err| db("memory history", err))?;
    Ok(rows
        .iter()
        .map(|row| MemoryHistoryEntry {
            event: row.get(0),
            old_content: row.get(1),
            new_content: row.get(2),
            actor: row.get(3),
            at: row.get(4),
        })
        .collect())
}

// ── Chat integration ────────────────────────────────────────────────────

/// "remember that …", "please remember …", "from now on …", "always …",
/// "never …": the user asks to keep something. Returns the statement.
pub fn explicit_memory_request(message: &str) -> Option<String> {
    // Only the sentence that asks: "Remember that I prefer X. I work at Y.
    // What is Z?" keeps "I prefer X"; the rest is left to inference.
    let text = first_sentence(message.trim());
    let lower = text.to_lowercase();
    let prefixes = [
        "please remember that ",
        "please remember ",
        "remember that ",
        "remember: ",
        "remember ",
        "note that ",
        "keep in mind that ",
        "keep in mind ",
        "from now on, ",
        "from now on ",
    ];
    for prefix in prefixes {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let statement = text[text.len() - rest.len()..].trim().trim_end_matches(['.', '!']).trim();
            if statement.split_whitespace().count() >= 2 {
                let keep = if prefix.starts_with("from now on") { text.trim_end_matches(['.', '!']) } else { statement };
                return Some(keep.to_string());
            }
        }
    }
    for prefix in ["always ", "never "] {
        if lower.starts_with(prefix) && !lower.ends_with('?') && text.split_whitespace().count() >= 3 {
            return Some(text.trim_end_matches(['.', '!']).to_string());
        }
    }
    None
}

/// The extractor's event date, unless it looks invented: a date with no
/// stated year that is more than about a year from when the messages were
/// said (models fill in a training-time year for undated facts).
fn plausible_event_date(date: Option<String>, observed: Option<&str>, conversation: &str) -> Option<String> {
    let date = date?;
    let (Some(when), Some(said)) = (parse_when(&date), observed.and_then(parse_when)) else { return Some(date) };
    let year = when.format("%Y").to_string();
    let close = (when - said).num_days().abs() <= 400;
    (close || conversation.contains(&year)).then_some(date)
}

/// Text up to the end of its first sentence (". ", "! ", "? " or a line break).
fn first_sentence(text: &str) -> &str {
    let mut end = text.len();
    for (i, c) in text.char_indices() {
        if c == '\n' {
            end = i;
            break;
        }
        if matches!(c, '.' | '!' | '?') {
            let next = text[i + c.len_utf8()..].chars().next();
            if next.is_none_or(char::is_whitespace) {
                end = i + c.len_utf8();
                break;
            }
        }
    }
    text[..end].trim()
}

/// Kind for an explicit request: instructions about answers are preferences.
pub fn explicit_kind(statement: &str) -> &'static str {
    let lower = statement.to_lowercase();
    if ["always", "never", "from now on", "prefer", "answer", "reply", "respond", "cite", "format", "explain"]
        .iter()
        .any(|w| lower.contains(w))
    {
        "preference"
    } else {
        "fact"
    }
}

/// Memories to put in the agent prompt for this question: relevant ones
/// plus every preference (they apply to all answers).
pub async fn context_memories(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let opts = SearchOpts { keyword: true, history: History::Auto, touch: true, rerank: false };
    let mut out = search_with_client(&client, &key, query, scope, CONTEXT_MEMORIES, embedding, opts).await?;
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let preferences = client
        .query(
            format!(
                "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
                 AND (expires_at IS NULL OR expires_at > now()) AND kind IN ('preference', 'procedure'){filter} \
                 ORDER BY updated_at DESC LIMIT 10"
            )
            .as_str(),
            &refs,
        )
        .await
        .map_err(|err| db("memory preferences", err))?;
    for row in preferences {
        let memory = row_to_memory(&row);
        if !out.iter().any(|m| m.id == memory.id) {
            out.push(memory);
        }
    }
    Ok(out)
}

/// Session memory: what was learned earlier in this conversation (newest
/// first), so it stays in view after the turns that taught it leave the
/// chat history window.
pub async fn session_memories(project_path: &str, scope: &MemoryScope, session_id: &str, limit: i64) -> Result<Vec<Memory>, String> {
    if session_id.trim().is_empty() {
        return Ok(Vec::new());
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 3, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key, &session_id];
    for p in &params {
        refs.push(p);
    }
    let limit = limit.clamp(1, 50);
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1 AND session_id = $2 AND valid_to IS NULL AND status = 'active' \
         AND (expires_at IS NULL OR expires_at > now()){filter} ORDER BY updated_at DESC LIMIT {limit}"
    );
    let rows = client.query(sql.as_str(), &refs).await.map_err(|err| db("session memory", err))?;
    Ok(rows.iter().map(row_to_memory).collect())
}

/// Prompt block for memories, with those from the current conversation
/// (session memory) listed first under their own heading.
pub fn memory_prompt_block_for_session(memories: &[Memory], session_id: &str) -> Option<String> {
    let (here, earlier): (Vec<Memory>, Vec<Memory>) = memories
        .iter()
        .cloned()
        .partition(|m| !session_id.is_empty() && m.session_id == session_id);
    let mut block = memory_prompt_block(&earlier).unwrap_or_default();
    if !here.is_empty() {
        let mut part = String::from("Learned earlier in this conversation (fallible, not evidence):\n");
        for memory in &here {
            part.push_str(&format!("- [{}] {}\n", memory.kind.replace('_', " "), memory.content));
        }
        block = if block.is_empty() { part } else { format!("{part}\n{block}") };
    }
    (!block.is_empty()).then_some(block)
}

/// Prompt block for memories. They are labelled as fallible context so the
/// model follows preferences without citing memory as evidence.
pub fn memory_prompt_block(memories: &[Memory]) -> Option<String> {
    if memories.is_empty() {
        return None;
    }
    let mut block = String::from(
        "User memory (fallible context from earlier conversations, not evidence; follow preferences and corrections, \
         never cite memory as a source, and if a memory conflicts with a document, say so and trust the document):\n",
    );
    for memory in memories {
        block.push_str(&format!("- [{}] {}{}\n", memory.kind.replace('_', " "), memory.content, replaced_note(memory)));
    }
    Some(block)
}

/// " (no longer current since 7 May 2023)" for a replaced memory, else "".
pub fn replaced_note(memory: &Memory) -> String {
    match &memory.valid_to {
        Some(until) => format!(" (no longer current since {})", human_day(until)),
        None => String::new(),
    }
}

// ── Tauri commands (desktop and web bridge) ─────────────────────────────

fn local_scope() -> MemoryScope {
    MemoryScope::default()
}

#[tauri::command]
pub async fn memory_list(project_path: String, include_replaced: Option<bool>) -> Result<Vec<Memory>, String> {
    list_memories(&project_path, &local_scope(), 500, include_replaced.unwrap_or(false)).await
}

#[tauri::command]
pub async fn memory_add(project_path: String, content: String, kind: Option<String>) -> Result<MemoryEvent, String> {
    let embedding = crate::commands::source_index::stored_embedding_config();
    add_memory(
        &project_path,
        NewMemory { content, kind, origin: Some("user_stated".to_string()), ..Default::default() },
        embedding.as_ref(),
    )
    .await
}

#[tauri::command]
pub async fn memory_update(project_path: String, id: i64, content: String) -> Result<Memory, String> {
    let embedding = crate::commands::source_index::stored_embedding_config();
    update_memory(&project_path, id, &content, embedding.as_ref()).await
}

#[tauri::command]
pub async fn memory_delete(project_path: String, id: i64) -> Result<bool, String> {
    delete_memory(&project_path, id).await
}

#[tauri::command]
pub async fn memory_delete_all(project_path: String) -> Result<u64, String> {
    delete_all(&project_path, &local_scope()).await
}

#[tauri::command]
pub async fn memory_history_cmd(project_path: String, id: i64) -> Result<Vec<MemoryHistoryEntry>, String> {
    memory_history(&project_path, id).await
}

#[tauri::command]
pub async fn memory_proposals(project_path: String) -> Result<Vec<Memory>, String> {
    list_proposals(&project_path, &local_scope(), 200).await
}

#[tauri::command]
pub async fn memory_approve(project_path: String, id: i64, content: Option<String>) -> Result<Memory, String> {
    let embedding = crate::commands::source_index::stored_embedding_config();
    approve_memory(&project_path, id, content.as_deref(), embedding.as_ref()).await
}

#[tauri::command]
pub async fn memory_reject(project_path: String, id: i64) -> Result<bool, String> {
    reject_memory(&project_path, id).await
}

/// The local person's memories folded into one profile (the desktop's chat
/// model builds it when memories changed).
#[tauri::command]
pub async fn memory_profile(
    app: tauri::AppHandle,
    project_path: String,
    refresh: Option<bool>,
) -> Result<crate::commands::memory_profile::MemoryProfile, String> {
    let llm = crate::api_server::load_agent_runtime_config(&app, None).llm;
    crate::commands::memory_profile::profile(&project_path, &local_scope(), llm.as_ref(), refresh.unwrap_or(false)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memories_are_attributed_to_their_messages() {
        let msg = |id: Option<&str>, content: &str| ChatMessage { role: "user".into(), content: content.into(), id: id.map(str::to_string) };
        let batch = [msg(Some("m1"), "I just adopted a greyhound named Pixel."), msg(Some("m2"), "I prefer my coffee black, no sugar."), msg(None, "Pixel loves the park.")];
        assert_eq!(attribute_sources("User adopted a greyhound named Pixel", &batch), vec!["m1"]);
        assert_eq!(attribute_sources("User prefers black coffee without sugar", &batch), vec!["m2"]);
        // Nothing telling: every id, so forgetting still removes it.
        assert_eq!(attribute_sources("User is happy", &batch), vec!["m1", "m2"]);
        assert!(attribute_sources("anything", &[msg(None, "anything")]).is_empty());
    }

    #[test]
    fn explicit_requests_are_detected() {
        assert_eq!(explicit_memory_request("Remember that my exam is on 12 December.").as_deref(), Some("my exam is on 12 December"));
        assert_eq!(explicit_memory_request("please remember I study BA History").as_deref(), Some("I study BA History"));
        assert_eq!(explicit_memory_request("From now on, cite page numbers.").as_deref(), Some("From now on, cite page numbers"));
        assert_eq!(explicit_memory_request("Always answer in bullet points").as_deref(), Some("Always answer in bullet points"));
        assert_eq!(explicit_memory_request("Always?"), None);
        assert_eq!(explicit_memory_request("Do you remember the Mauryas?"), None);
        assert_eq!(explicit_memory_request("remember me"), None);
        assert_eq!(explicit_kind("From now on, cite page numbers"), "preference");
        assert_eq!(explicit_kind("my exam is on 12 December"), "fact");
        assert_eq!(
            explicit_memory_request("Remember that I prefer short answers with page numbers. I'm a technician at Lucid. What brake fluid?").as_deref(),
            Some("I prefer short answers with page numbers"),
            "only the sentence that asks is kept",
        );
        assert_eq!(first_sentence("Use v2.1 of the API.\nThanks"), "Use v2.1 of the API.");
    }

    #[test]
    fn sentence_openers_are_not_names_and_invented_years_are_dropped() {
        assert_eq!(entity_keys("Always cite page numbers from the Lucid Air manual"), vec!["lucid", "air"]);
        assert_eq!(entity_keys("My mentor Priya works at Acme"), vec!["priya", "acme"]);
        let said = Some("2026-12-03T00:00:00Z");
        let convo = "[3 December 2026] I'm a service technician at Lucid.";
        assert_eq!(plausible_event_date(Some("2023-12-03T00:00:00Z".into()), said, convo), None, "a training-time year");
        assert!(plausible_event_date(Some("2026-11-26T00:00:00Z".into()), said, convo).is_some(), "last week");
        assert!(plausible_event_date(Some("2019-06-01T00:00:00Z".into()), said, "I moved to Pune in 2019").is_some(), "stated year");
        assert!(plausible_event_date(Some("2019-06-01T00:00:00Z".into()), None, "").is_some(), "nothing to check against");
    }

    #[test]
    fn extraction_reply_is_parsed_and_bad_ids_dropped() {
        let raw = "Sure: {\"memories\": [{\"text\": \"User prefers short answers\", \"kind\": \"preference\", \"replaces\": 2}, {\"text\": \"x\", \"replaces\": 9}, {\"text\": \" \"}]}";
        let items = parse_extracted(raw, 2).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].replaces, Some(2));
        assert_eq!(items[1].replaces, None, "number outside the list is ignored");
        assert!(parse_extracted("no json", 0).is_err());
        assert!(parse_extracted("{\"memories\": []}", 0).unwrap().is_empty());
    }

    #[test]
    fn helpers_normalize() {
        assert_eq!(normalize_kind(Some("Project Context")), "project_context");
        assert_eq!(normalize_kind(Some("weird")), "fact");
        assert_eq!(canonical("User prefers: page-citations!"), "user prefers page citations");
        assert_eq!(parse_expiry(Some("2026-12-31")).unwrap().as_deref(), Some("2026-12-31T23:59:59Z"));
        assert!(parse_expiry(Some("next week")).is_err());
        let prompt = extraction_prompt(&[ChatMessage { id: None, role: "user".into(), content: "hi".into() }], &[(55, "User is a student".into())]);
        assert!(prompt.contains("1: User is a student") && !prompt.contains("55"));
        let block = memory_prompt_block(&[]).is_none();
        assert!(block);
    }

    #[test]
    fn reads_the_dates_callers_send() {
        let day = |s: &str| parse_when(s).map(rfc3339);
        assert_eq!(day("1683554160").as_deref(), Some("2023-05-08T13:56:00Z"), "unix seconds");
        assert_eq!(day("1683554160000").as_deref(), Some("2023-05-08T13:56:00Z"), "unix milliseconds");
        assert_eq!(day("2023-05-08T13:56:00+00:00").as_deref(), Some("2023-05-08T13:56:00Z"));
        assert_eq!(day("2023-05-08").as_deref(), Some("2023-05-08T00:00:00Z"));
        assert_eq!(day("1:56 pm on 8 May, 2023").as_deref(), Some("2023-05-08T13:56:00Z"), "LoCoMo style");
        assert_eq!(day("10:04 AM on 25 May 2023").as_deref(), Some("2023-05-25T10:04:00Z"));
        assert_eq!(day("8 May 2023").as_deref(), Some("2023-05-08T00:00:00Z"));
        assert_eq!(day("May 8, 2023").as_deref(), Some("2023-05-08T00:00:00Z"));
        assert_eq!(day("8 Sept 2023"), None, "unreadable dates are not guessed");
        assert_eq!(day("soon"), None);
        assert_eq!(leading_date("[8 May 2023] I went to a support group yesterday").map(rfc3339).as_deref(), Some("2023-05-08T00:00:00Z"));
        assert_eq!(leading_date("No date here [8 May 2023]"), None, "only a date at the start counts");
        let msg = |c: &str| ChatMessage { role: "Caroline".into(), content: c.into(), id: None };
        let latest = observed_from_messages(&[msg("[8 May 2023] hi"), msg("[9 May 2023] again"), msg("no date")]);
        assert_eq!(latest.map(rfc3339).as_deref(), Some("2023-05-09T00:00:00Z"));
        assert_eq!(human_day("2023-05-07T00:00:00Z"), "7 May 2023");
    }

    #[test]
    fn recency_is_gentle_and_spares_standing_preferences() {
        assert!((recency_factor("fact", 0.0) - DECAY_MAX).abs() < 1e-9, "just used");
        let month = recency_factor("fact", 30.0);
        assert!(month < DECAY_MAX && month > DECAY_MIN, "{month}");
        assert!((recency_factor("fact", 3650.0) - DECAY_MIN).abs() < 1e-3, "never below the floor");
        assert!(recency_factor("fact", -5.0) <= DECAY_MAX, "clock skew is not a boost");
        for kind in EVERGREEN_KINDS {
            assert!(recency_factor(kind, 3650.0) >= 1.0, "{kind} is never dampened");
        }
        // A strong old match still beats a weak fresh one.
        let strong_idle = final_score(1.0 / 61.0, "fact", 0.9, 365.0, false, false);
        let weak_fresh = final_score(1.0 / 70.0, "fact", 0.9, 0.0, false, false);
        assert!(weak_fresh > strong_idle * 0.9, "recency matters…");
        assert!(final_score(1.0 / 61.0, "fact", 0.9, 365.0, false, false) > final_score(1.0 / 120.0, "fact", 0.9, 0.0, false, false), "…but relevance leads");
    }

    #[test]
    fn replaced_memories_rank_lower_unless_the_past_is_asked() {
        let current = final_score(0.02, "fact", 0.9, 1.0, false, false);
        let replaced = final_score(0.02, "fact", 0.9, 1.0, true, false);
        assert!((replaced / current - REPLACED_WEIGHT).abs() < 1e-9);
        assert_eq!(final_score(0.02, "fact", 0.9, 1.0, true, true), current, "full weight for past questions");
        assert!(asks_about_past("Where did Caroline live before she moved?"));
        assert!(asks_about_past("What did she use to eat for breakfast?") || asks_about_past("What did she used to eat?"));
        assert!(asks_about_past("Which team was he on in 2022?"));
        assert!(asks_about_past("Has her job changed?"));
        assert!(!asks_about_past("Where does Caroline work?"));
        assert!(!asks_about_past("When did Melanie go camping?"), "a past-tense event is not a question about an earlier state");
        assert_eq!(History::from_flag(Some(true)), History::All);
        assert_eq!(History::from_flag(Some(false)), History::Current);
        assert_eq!(History::from_flag(None), History::Auto);
        let mut m = Memory {
            id: 1, content: "User works at Acme".into(), kind: "fact".into(), origin: "user_stated".into(),
            user_id: String::new(), agent_id: String::new(), run_id: String::new(), quote: String::new(),
            session_id: String::new(), confidence: 0.9, metadata: Value::Null, created_at: String::new(),
            updated_at: String::new(), observed_at: None, valid_from: None, valid_to: None, expires_at: None,
            replaced_by: None, last_accessed_at: None, access_count: 0, entities: vec![], status: "active".into(), score: None,
        };
        assert_eq!(replaced_note(&m), "");
        m.valid_to = Some("2024-03-01T00:00:00Z".into());
        assert_eq!(replaced_note(&m), " (no longer current since 1 March 2024)");
        assert!(memory_prompt_block(&[m]).unwrap().contains("User works at Acme (no longer current since 1 March 2024)"));
    }

    #[test]
    fn entities_come_from_names_and_the_extractor() {
        assert_eq!(entity_keys("User met Priya Nair at Acme in Boston last May"), vec!["priya", "nair", "acme", "boston"]);
        assert_eq!(entity_keys("[8 May 2023] Caroline: I went to the LGBTQ support group"), vec!["caroline", "lgbtq"]);
        assert!(entity_keys("where does the user work?").is_empty());
        let merged = merge_entities(&[&["Caroline".to_string(), "Boston  Marathon".to_string()], &["caroline".to_string(), "User".to_string()]]);
        assert_eq!(merged, vec!["caroline", "boston marathon"], "lowercased, deduplicated, placeholders dropped");
        let raw = r#"{"memories":[{"text":"Caroline joined Globex","entities":["Caroline","Globex"]}]}"#;
        assert_eq!(parse_extracted(raw, 0).unwrap()[0].entities, vec!["Caroline", "Globex"]);
    }

    #[test]
    fn trust_weights_stated_over_inferred_and_boosts_corrections() {
        let stated = trust_factor("fact", 0.9);
        let inferred = trust_factor("fact", 0.6);
        assert!((stated - 1.08).abs() < 1e-6 && (inferred - 1.02).abs() < 1e-6, "{stated} {inferred}");
        assert!((trust_factor("correction", 0.9) / stated - CORRECTION_BOOST).abs() < 1e-9);
        assert!(trust_factor("fact", 7.0) <= 1.1 + 1e-9, "confidence is clamped");
        assert!(final_score(0.02, "fact", 0.9, 1.0, false, false) > final_score(0.02, "fact", 0.6, 1.0, false, false));
    }

    #[test]
    fn default_expiry_is_opt_in_per_kind() {
        assert!(parse_ttl(None).is_empty(), "nothing expires unless configured");
        let ttl = parse_ttl(Some(r#"{"project_context": 180, "event": 0, "nonsense": 9}"#));
        assert_eq!(ttl.get("project_context"), Some(&180));
        assert!(!ttl.contains_key("event"), "zero days means never");
        assert!(!ttl.contains_key("nonsense"), "unknown kinds are ignored");
        assert!(parse_ttl(Some("not json")).is_empty());
    }

    #[test]
    fn extracted_dates_are_read_or_dropped() {
        let raw = r#"{"memories":[{"text":"Caroline went to a support group","kind":"event","date":"2023-05-07"},
            {"text":"Caroline likes hiking","date":"sometime"}]}"#;
        let items = parse_extracted(raw, 0).unwrap();
        assert_eq!(items[0].date.as_deref(), Some("2023-05-07T00:00:00Z"));
        assert_eq!(items[1].date, None, "an unreadable date is dropped, not stored");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn memory_lifecycle_against_postgres() {
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let project = std::env::temp_dir().join(format!("llm-wiki-memory-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let asha = MemoryScope { user_id: "asha".into(), ..Default::default() };
        let ravi = MemoryScope { user_id: "ravi".into(), ..Default::default() };
        let add = |content: &str, scope: &MemoryScope, kind: &str| NewMemory {
            content: content.into(),
            kind: Some(kind.into()),
            scope: scope.clone(),
            ..Default::default()
        };

        let first = add_memory(&project, add("User prepares for the BA History exam in December", &asha, "project_context"), Some(&embedding)).await.unwrap();
        assert_eq!(first.event, "ADD");
        let again = add_memory(&project, add("user prepares for the BA history exam in December!", &asha, "fact"), Some(&embedding)).await.unwrap();
        assert_eq!((again.event.as_str(), again.id), ("UPDATE", first.id), "same words refresh, not duplicate");
        add_memory(&project, add("Always cite page numbers", &asha, "preference"), Some(&embedding)).await.unwrap();
        add_memory(&project, add("User works on the Agilitas MSA renewal", &ravi, "fact"), Some(&embedding)).await.unwrap();

        let found = search_memories(&project, "When is the history exam?", &asha, 5, Some(&embedding)).await.unwrap();
        assert_eq!(found.first().map(|m| m.id), Some(first.id));
        assert!(found.iter().all(|m| m.user_id == "asha"), "scope isolates users");
        let context = context_memories(&project, "Tell me about the Mauryas", &asha, Some(&embedding)).await.unwrap();
        assert!(context.iter().any(|m| m.content == "Always cite page numbers"), "preferences always apply");
        assert!(memory_prompt_block(&context).unwrap().contains("not evidence"));

        let edited = update_memory(&project, first.id, "User prepares for the BA History exam on 12 December", Some(&embedding)).await.unwrap();
        assert!(edited.content.contains("12 December"));
        let history = memory_history(&project, first.id).await.unwrap();
        assert_eq!(history.iter().map(|h| h.event.as_str()).collect::<Vec<_>>(), vec!["ADD", "CONFIRM", "UPDATE"]);

        // Replacement closes the old memory and keeps it listable.
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let newer = add_memory(&project, add("User's exam moved to 15 December", &asha, "fact"), Some(&embedding)).await.unwrap();
        close_memory(&client, &key, first.id, Some(newer.id), "user").await.unwrap();
        let active = list_memories(&project, &asha, 50, false).await.unwrap();
        assert!(active.iter().all(|m| m.id != first.id));
        let all = list_memories(&project, &asha, 50, true).await.unwrap();
        let closed = all.iter().find(|m| m.id == first.id).unwrap();
        assert_eq!(closed.replaced_by, Some(newer.id));
        assert!(closed.valid_to.is_some());

        // Event time: when it was said and when it became true, apart from storage time.
        let job = add_memory(
            &project,
            NewMemory {
                observed_at: Some("1:56 pm on 8 May, 2023".into()),
                valid_from: Some("2021-09-01".into()),
                ..add("User works at Acme as an analyst", &asha, "fact")
            },
            Some(&embedding),
        )
        .await
        .unwrap();
        let stored = get_memory(&project, job.id).await.unwrap().unwrap();
        assert_eq!(stored.observed_at.as_deref(), Some("2023-05-08T13:56:00Z"));
        assert_eq!(stored.valid_from.as_deref(), Some("2021-09-01T00:00:00Z"));
        let new_job = add_memory(
            &project,
            NewMemory { observed_at: Some("2024-03-10".into()), valid_from: Some("2024-03-01".into()), ..add("User works at Globex as a manager", &asha, "fact") },
            Some(&embedding),
        )
        .await
        .unwrap();
        close_memory(&client, &key, job.id, Some(new_job.id), "agent_inferred").await.unwrap();
        let old_job = get_memory(&project, job.id).await.unwrap().unwrap();
        assert_eq!(old_job.valid_to.as_deref(), Some("2024-03-01T00:00:00Z"), "true until its replacement became true");

        // Replaced memories stay searchable: never with Current, ranked lower
        // with All, and joining Auto only for questions about the past.
        let ids = |found: &[Memory]| found.iter().map(|m| m.id).collect::<Vec<_>>();
        let now_q = search_memories_with(&project, "Where does the user work Acme Globex", &asha, 10, Some(&embedding), History::Current).await.unwrap();
        assert!(!ids(&now_q).contains(&job.id) && ids(&now_q).contains(&new_job.id), "{now_q:?}");
        let auto_now = search_memories(&project, "Where does the user work Acme Globex", &asha, 10, Some(&embedding)).await.unwrap();
        assert!(!ids(&auto_now).contains(&job.id), "present questions see the current state");
        let auto_past = search_memories(&project, "Where did the user work before Globex? Acme", &asha, 10, Some(&embedding)).await.unwrap();
        let found_old = auto_past.iter().find(|m| m.id == job.id).expect("past questions find the replaced memory");
        assert!(found_old.is_replaced());
        let all_q = search_memories_with(&project, "user work Acme Globex", &asha, 10, Some(&embedding), History::All).await.unwrap();
        assert!(ids(&all_q).contains(&job.id) && ids(&all_q).contains(&new_job.id));

        // Entities: stored from the content and the caller, used to find memories by name.
        let met = add_memory(
            &project,
            NewMemory { entities: vec!["Priya Nair".into()], ..add("User met Priya at the robotics fair", &asha, "event") },
            Some(&embedding),
        )
        .await
        .unwrap();
        let stored = get_memory(&project, met.id).await.unwrap().unwrap();
        assert!(stored.entities.contains(&"priya nair".to_string()) && stored.entities.contains(&"priya".to_string()), "{:?}", stored.entities);
        let by_name = entity_memories(&client, &key, &asha, &["priya".to_string()], 10).await.unwrap();
        assert_eq!(by_name.iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![met.id]);
        assert!(entity_memories(&client, &key, &ravi, &["priya".to_string()], 10).await.unwrap().is_empty(), "scoped");
        let found = search_memories(&project, "What do I know about Priya?", &asha, 5, Some(&embedding)).await.unwrap();
        assert_eq!(found.first().map(|m| m.id), Some(met.id));

        // Profile: empty without memories, needs an LLM to build, cached afterwards.
        let nobody = MemoryScope { user_id: "nobody".into(), ..Default::default() };
        let empty = crate::commands::memory_profile::profile(&project, &nobody, None, false).await.unwrap();
        assert_eq!((empty.content.as_str(), empty.memory_count), ("", 0));
        let needs_llm = crate::commands::memory_profile::profile(&project, &asha, None, false).await.unwrap_err();
        assert!(needs_llm.contains("Configure an LLM"), "{needs_llm}");

        // Proposals: invisible to search until approved; approval applies the replacement.
        let base = add_memory(&project, add("User lives in Pune", &asha, "fact"), Some(&embedding)).await.unwrap();
        let proposed = add_memory(
            &project,
            NewMemory {
                status: Some("proposed".into()),
                metadata: Some(serde_json::json!({ "replaces": base.id })),
                ..add("User lives in Mumbai now", &asha, "fact")
            },
            Some(&embedding),
        )
        .await
        .unwrap();
        assert_eq!(proposed.event, "PROPOSE");
        let hidden = search_memories(&project, "Where does the user live Mumbai", &asha, 10, Some(&embedding)).await.unwrap();
        assert!(hidden.iter().all(|m| m.id != proposed.id), "a proposal is not used");
        assert!(list_memories(&project, &asha, 100, true).await.unwrap().iter().all(|m| m.id != proposed.id));
        assert_eq!(list_proposals(&project, &asha, 10).await.unwrap().iter().map(|m| m.id).collect::<Vec<_>>(), vec![proposed.id]);
        assert!(list_proposals(&project, &ravi, 10).await.unwrap().is_empty(), "scoped");
        let approved = approve_memory(&project, proposed.id, Some("User lives in Mumbai since 2025"), Some(&embedding)).await.unwrap();
        assert_eq!((approved.status.as_str(), approved.content.as_str()), ("active", "User lives in Mumbai since 2025"));
        assert_eq!(get_memory(&project, base.id).await.unwrap().unwrap().replaced_by, Some(proposed.id), "approval closes the replaced memory");
        assert!(approve_memory(&project, proposed.id, None, Some(&embedding)).await.is_err(), "only proposals can be approved");
        let unwanted = add_memory(&project, NewMemory { status: Some("proposed".into()), ..add("User dislikes tea", &asha, "preference") }, Some(&embedding)).await.unwrap();
        assert!(reject_memory(&project, unwanted.id).await.unwrap());
        assert!(get_memory(&project, unwanted.id).await.unwrap().is_none(), "rejected proposals are gone");
        assert!(reject_memory(&project, approved.id).await.is_err(), "active memories are deleted, not rejected");
        // The same proposal twice is one proposal; saying it outright approves it.
        let pending = add_memory(&project, NewMemory { status: Some("proposed".into()), ..add("User repairs brake systems", &asha, "fact") }, Some(&embedding)).await.unwrap();
        let again = add_memory(&project, NewMemory { status: Some("proposed".into()), ..add("User repairs brake systems.", &asha, "fact") }, Some(&embedding)).await.unwrap();
        assert_eq!((again.id, again.event.as_str()), (pending.id, "UPDATE"), "no second proposal");
        assert_eq!(list_proposals(&project, &asha, 10).await.unwrap().len(), 1);
        add_memory(&project, add("user repairs brake systems", &asha, "fact"), Some(&embedding)).await.unwrap();
        assert_eq!(get_memory(&project, pending.id).await.unwrap().unwrap().status, "active", "stated outright, it is approved");
        assert!(list_proposals(&project, &asha, 10).await.unwrap().is_empty());

        // Forgetting messages deleted upstream takes the memories drawn from them.
        let said = |id: &str, text: &str| ChatMessage { role: "Asha".into(), content: text.into(), id: Some(id.into()) };
        crate::commands::conversation::record(&project, &[said("m1", "I moved to Goa."), said("m2", "I like tea.")], &asha, "s-forget", None, None)
            .await
            .unwrap();
        let from_m1 = add_memory(&project, NewMemory { source_ids: vec!["m1".into()], ..add("User moved to Goa", &asha, "fact") }, Some(&embedding)).await.unwrap();
        let from_m2 = add_memory(&project, NewMemory { source_ids: vec!["m2".into()], ..add("User likes tea", &asha, "preference") }, Some(&embedding)).await.unwrap();
        assert_eq!(forget_messages(&project, &ravi, &["m1".into()]).await.unwrap(), (0, 0), "another person's messages are out of reach");
        assert_eq!(forget_messages(&project, &asha, &["m1".into(), " ".into()]).await.unwrap(), (1, 1));
        assert!(get_memory(&project, from_m1.id).await.unwrap().is_none());
        assert!(get_memory(&project, from_m2.id).await.unwrap().is_some(), "memories from other messages stay");
        assert_eq!(forget_messages(&project, &asha, &[]).await.unwrap(), (0, 0));

        // Async events: only their owner sees them.
        let event = crate::commands::memory_events::create(&project, "asha").await.unwrap();
        let pending = crate::commands::memory_events::get(&project, &event, "asha").await.unwrap().unwrap();
        assert_eq!(pending.status, "PENDING");
        assert!(crate::commands::memory_events::get(&project, &event, "ravi").await.unwrap().is_none());
        let outcome: Result<Vec<MemoryEvent>, String> = Ok(vec![MemoryEvent { id: 1, memory: "m".into(), event: "ADD".into(), previous: None }]);
        crate::commands::memory_events::finish(&event, &outcome).await.unwrap();
        let done = crate::commands::memory_events::get(&project, &event, "asha").await.unwrap().unwrap();
        assert_eq!(done.status, "SUCCEEDED");
        assert_eq!(done.results[0]["event"], "ADD");
        crate::commands::memory_events::finish(&event, &Err("model timed out".into())).await.unwrap();
        let failed = crate::commands::memory_events::get(&project, &event, "asha").await.unwrap().unwrap();
        assert_eq!((failed.status.as_str(), failed.error.as_deref()), ("FAILED", Some("model timed out")));

        // Recency: what a search returns is stamped as used.
        let used = get_memory(&project, new_job.id).await.unwrap().unwrap();
        assert!(used.last_accessed_at.is_some() && used.access_count >= 3, "{used:?}");
        let unused = add_memory(&project, add("User keeps bees on the balcony", &asha, "fact"), Some(&embedding)).await.unwrap();
        assert_eq!(get_memory(&project, unused.id).await.unwrap().unwrap().access_count, 0);

        // Expired memories are not retrieved.
        add_memory(&project, NewMemory { expires_at: Some("2020-01-01".into()), ..add("User has a library card valid until 2020", &asha, "fact") }, Some(&embedding)).await.unwrap();
        let library = search_memories(&project, "library card", &asha, 5, Some(&embedding)).await.unwrap();
        assert!(library.iter().all(|m| !m.content.contains("library card")), "{library:?}");

        // Delete erases the text from history too.
        assert!(delete_memory(&project, first.id).await.unwrap());
        let history = memory_history(&project, first.id).await.unwrap();
        assert!(history.iter().all(|h| h.old_content.is_none() && h.new_content.is_none()));
        assert_eq!(history.last().unwrap().event, "DELETE");
        assert!(delete_all(&project, &MemoryScope::default()).await.unwrap() >= 3);
        assert!(list_memories(&project, &MemoryScope::default(), 50, true).await.unwrap().is_empty());
        set_active_config(None);
    }
}
