//! Feedback on chat answers (thumbs up or down, with an optional comment),
//! and what it teaches retrieval.
//!
//! Each rating is stored with the question (and its embedding), the answer,
//! and the passages the answer used. When a later question is close in
//! meaning to a rated one, the passages behind a liked answer rank a little
//! higher and those behind a disliked one a little lower (at most ±25%).
//! Admins list poorly rated answers to fix the wiki or the sources.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tokio_postgres::Client;

use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, embed_texts, embedding_usable, project_key, vector_literal};

const SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS llmwiki_answer_feedback (
    id              bigserial   PRIMARY KEY,
    project_key     text        NOT NULL,
    user_id         text        NOT NULL DEFAULT '',
    session_id      text        NOT NULL DEFAULT '',
    question        text        NOT NULL,
    answer          text        NOT NULL DEFAULT '',
    rating          smallint    NOT NULL,
    comment         text        NOT NULL DEFAULT '',
    refs            jsonb       NOT NULL DEFAULT '[]'::jsonb,
    embedding_model text,
    dims            integer,
    embedding       vector,
    created_at      timestamptz NOT NULL DEFAULT now(),
    UNIQUE (project_key, user_id, session_id, question)
);
CREATE INDEX IF NOT EXISTS llmwiki_answer_feedback_project ON llmwiki_answer_feedback (project_key, created_at DESC);
"#;

/// Questions at least this similar (cosine) share their feedback.
const SIMILAR_QUESTION: f64 = 0.85;
/// Largest change feedback makes to a passage's score.
const MAX_BOOST: f64 = 0.25;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackRef {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackInput {
    #[serde(default)]
    pub session_id: String,
    pub question: String,
    #[serde(default)]
    pub answer: String,
    /// 1 (good) or -1 (bad); 0 withdraws an earlier rating.
    pub rating: i16,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub references: Vec<FeedbackRef>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackEntry {
    pub id: i64,
    pub user_id: String,
    pub question: String,
    pub answer: String,
    pub rating: i16,
    pub comment: String,
    pub references: Vec<FeedbackRef>,
    pub created_at: String,
}

async fn ensure_schema(client: &Client) -> Result<(), String> {
    use std::sync::{Mutex, OnceLock};
    static READY: OnceLock<Mutex<std::collections::BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    crate::commands::source_index::ensure_once(&client, "feedback", SCHEMA_SQL).await.map_err(|err| format!("feedback schema: {err}"))?;
    if let Ok(mut set) = READY.get_or_init(Default::default).lock() {
        set.insert(id);
    }
    Ok(())
}

/// Store (or replace, or with rating 0 withdraw) one person's rating of an answer.
pub async fn record(
    project_path: &str,
    user_id: &str,
    input: FeedbackInput,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<(), String> {
    let question = input.question.trim();
    if question.is_empty() {
        return Err("question is required".to_string());
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    if input.rating == 0 {
        client
            .execute(
                "DELETE FROM llmwiki_answer_feedback WHERE project_key = $1 AND user_id = $2 AND session_id = $3 AND question = $4",
                &[&key, &user_id, &input.session_id, &question],
            )
            .await
            .map_err(|err| format!("feedback delete failed: {err}"))?;
        return Ok(());
    }
    let rating = input.rating.signum();
    let refs = serde_json::to_string(&input.references.iter().take(40).collect::<Vec<_>>()).unwrap_or_else(|_| "[]".to_string());
    let answer: String = input.answer.chars().take(8_000).collect();
    let comment: String = input.comment.chars().take(2_000).collect();
    let vector = match embedding.filter(|cfg| embedding_usable(cfg)) {
        Some(cfg) => match embed_texts(&[question.to_string()], cfg).await {
            Ok(v) if !v.is_empty() && !v[0].is_empty() => Some((cfg.model.trim().to_string(), v[0].len() as i32, vector_literal(&v[0]))),
            _ => None,
        },
        None => None,
    };
    let (model, dims, literal) = match vector {
        Some((m, d, l)) => (Some(m), Some(d), Some(l)),
        None => (None, None, None),
    };
    client
        .execute(
            "INSERT INTO llmwiki_answer_feedback (project_key, user_id, session_id, question, answer, rating, comment, refs, embedding_model, dims, embedding) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8::text::jsonb,$9,$10,$11::text::vector) \
             ON CONFLICT (project_key, user_id, session_id, question) DO UPDATE SET answer = EXCLUDED.answer, rating = EXCLUDED.rating, \
               comment = EXCLUDED.comment, refs = EXCLUDED.refs, embedding_model = EXCLUDED.embedding_model, dims = EXCLUDED.dims, \
               embedding = EXCLUDED.embedding, created_at = now()",
            &[&key, &user_id, &input.session_id, &question, &answer, &rating, &comment, &refs, &model, &dims, &literal],
        )
        .await
        .map_err(|err| format!("feedback save failed: {err}"))?;
    Ok(())
}

/// Recent ratings for a project, newest first; `only_negative` for the
/// answers people disliked.
pub async fn list(project_path: &str, limit: i64, only_negative: bool) -> Result<Vec<FeedbackEntry>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let rows = client
        .query(
            "SELECT id, user_id, question, answer, rating, comment, refs::text, to_char(created_at, 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_answer_feedback WHERE project_key = $1 AND ($3 = false OR rating < 0) ORDER BY created_at DESC LIMIT $2",
            &[&key, &limit.clamp(1, 500), &only_negative],
        )
        .await
        .map_err(|err| format!("feedback list failed: {err}"))?;
    Ok(rows
        .iter()
        .map(|r| FeedbackEntry {
            id: r.get(0),
            user_id: r.get(1),
            question: r.get(2),
            answer: r.get(3),
            rating: r.get(4),
            comment: r.get(5),
            references: serde_json::from_str(&r.get::<_, String>(6)).unwrap_or_default(),
            created_at: r.get(7),
        })
        .collect())
}

/// The chunk index a passage title ends with ("… #31").
pub(crate) fn chunk_of(title: &str) -> Option<i32> {
    title.rsplit_once('#')?.1.trim().parse().ok()
}

/// Score multipliers for passages, from ratings of questions close in
/// meaning to this one: (source path, chunk index) → factor in
/// [1 - MAX_BOOST, 1 + MAX_BOOST].
pub(crate) async fn passage_boosts(
    client: &Client,
    key: &str,
    model: &str,
    dims: i32,
    literal: &str,
) -> Result<HashMap<(String, i32), f64>, String> {
    ensure_schema(client).await?;
    let rows = client
        .query(
            "SELECT refs::text, rating, 1 - (embedding <=> $4::text::vector) FROM llmwiki_answer_feedback \
             WHERE project_key = $1 AND embedding_model = $2 AND dims = $3 \
             AND 1 - (embedding <=> $4::text::vector) >= $5 LIMIT 200",
            &[&key, &model, &dims, &literal, &SIMILAR_QUESTION],
        )
        .await
        .map_err(|err| format!("feedback lookup failed: {err}"))?;
    let mut votes: HashMap<(String, i32), f64> = HashMap::new();
    for row in rows {
        let refs: Vec<FeedbackRef> = serde_json::from_str(&row.get::<_, String>(0)).unwrap_or_default();
        let rating: i16 = row.get(1);
        let similarity: f64 = row.get(2);
        for r in refs.iter().filter(|r| r.kind == "source") {
            if let Some(chunk) = chunk_of(&r.title) {
                *votes.entry((r.path.clone(), chunk)).or_default() += rating as f64 * similarity;
            }
        }
    }
    Ok(votes
        .into_iter()
        .map(|(k, v)| (k, 1.0 + MAX_BOOST * (v / 2.0).clamp(-1.0, 1.0)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_chunk_from_a_passage_title() {
        assert_eq!(chunk_of("History of India.pdf — 1.3 Indus (pp. 14–16) #31"), Some(31));
        assert_eq!(chunk_of("Knowledge graph facts: Seleucus"), None);
    }
}

// ── Tauri commands (desktop: one local person) ──────────────────────────

#[tauri::command]
pub async fn submit_answer_feedback(project_path: String, feedback: serde_json::Value) -> Result<(), String> {
    let input: FeedbackInput = serde_json::from_value(feedback).map_err(|err| format!("invalid feedback: {err}"))?;
    let embedding = crate::commands::source_index::stored_embedding_config();
    record(&project_path, "", input, embedding.as_ref()).await
}

#[tauri::command]
pub async fn list_answer_feedback(project_path: String, limit: Option<i64>, only_negative: Option<bool>) -> Result<Vec<FeedbackEntry>, String> {
    list(&project_path, limit.unwrap_or(100), only_negative.unwrap_or(false)).await
}
