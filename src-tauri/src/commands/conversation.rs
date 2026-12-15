//! Raw conversation messages, searchable next to memories.
//!
//! Extracted memories are a summary and lose details ("Oliver hid his bone
//! in Melanie's slipper"). Every message given to the memory API, or said
//! by a person in the app's chat, is also kept as written, with its
//! speaker and the message before it, and searched by meaning and keywords.
//! Questions are then answered from memories (the gist) and messages (the
//! details) together. Scoped exactly like memories (user, agent, run).

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use tokio_postgres::Client;

use crate::commands::memory::{scope_filter, ChatMessage, MemoryScope};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, embed_texts, embedding_usable, md5_hex, project_key, vector_literal};

const SCHEMA_SQL: &str = r#"
CREATE EXTENSION IF NOT EXISTS vector;
CREATE TABLE IF NOT EXISTS llmwiki_conversation_messages (
    id              bigserial   PRIMARY KEY,
    project_key     text        NOT NULL,
    user_id         text        NOT NULL DEFAULT '',
    agent_id        text        NOT NULL DEFAULT '',
    run_id          text        NOT NULL DEFAULT '',
    session_id      text        NOT NULL DEFAULT '',
    position        integer     NOT NULL DEFAULT 0,
    speaker         text        NOT NULL DEFAULT '',
    content         text        NOT NULL,
    context         text        NOT NULL DEFAULT '',
    content_hash    text        NOT NULL,
    embedding_model text,
    dims            integer,
    embedding       vector,
    -- A message's own words count fully; the message before it only weakly.
    tsv             tsvector GENERATED ALWAYS AS (setweight(to_tsvector('simple', speaker || ' ' || content), 'A') || setweight(to_tsvector('simple', context), 'D')) STORED,
    created_at      timestamptz NOT NULL DEFAULT now(),
    UNIQUE (project_key, user_id, agent_id, run_id, session_id, content_hash)
);
CREATE INDEX IF NOT EXISTS llmwiki_conversation_messages_scope ON llmwiki_conversation_messages (project_key, user_id, agent_id, run_id);
CREATE INDEX IF NOT EXISTS llmwiki_conversation_messages_tsv ON llmwiki_conversation_messages USING gin (tsv);
-- When the message was said (from a leading "[date]" or the caller's
-- timestamp), apart from when it was stored.
ALTER TABLE llmwiki_conversation_messages ADD COLUMN IF NOT EXISTS observed_at timestamptz;
-- The message's id upstream, to forget it when it is deleted there.
ALTER TABLE llmwiki_conversation_messages ADD COLUMN IF NOT EXISTS external_id text;
"#;

const RRF_K: f64 = 60.0;
/// Messages below this cosine similarity are not matches by meaning.
const MIN_SIMILARITY: f64 = 0.2;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMessage {
    pub id: i64,
    pub session_id: String,
    pub speaker: String,
    pub content: String,
    /// The message before it ("speaker: text"), for understanding replies.
    pub context: String,
    pub score: f64,
    /// When it was said (storage time for messages kept before this existed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
}

async fn ensure_schema(client: &Client) -> Result<(), String> {
    use std::sync::{Mutex, OnceLock};
    static READY: OnceLock<Mutex<std::collections::BTreeSet<usize>>> = OnceLock::new();
    let id = client as *const Client as usize;
    if READY.get_or_init(Default::default).lock().map(|s| s.contains(&id)).unwrap_or(false) {
        return Ok(());
    }
    crate::commands::source_index::ensure_once(&client, "conversation", SCHEMA_SQL).await.map_err(|err| format!("conversation schema: {err}"))?;
    if let Ok(mut set) = READY.get_or_init(Default::default).lock() {
        set.insert(id);
    }
    Ok(())
}

/// Keep the messages people wrote. The assistant's replies (which mostly
/// come from documents) are kept only with `keep_assistant`, for callers whose
/// people later ask what the assistant told them. Returns how many were new.
/// Each message is dated by its own leading "[date]", else `observed_at`
/// (RFC 3339), else now.
pub async fn record(
    project_path: &str,
    messages: &[ChatMessage],
    scope: &MemoryScope,
    session_id: &str,
    observed_at: Option<&str>,
    keep_assistant: bool,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<usize, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let start: i32 = client
        .query_one(
            "SELECT COALESCE(max(position), 0) FROM llmwiki_conversation_messages WHERE project_key = $1 AND user_id = $2 \
             AND agent_id = $3 AND run_id = $4 AND session_id = $5",
            &[&key, &scope.user_id, &scope.agent_id, &scope.run_id, &session_id],
        )
        .await
        .map_err(|err| format!("conversation lookup failed: {err}"))?
        .get(0);
    let mut rows: Vec<(i32, String, String, String)> = Vec::new();
    let mut dates: Vec<Option<String>> = Vec::new();
    let mut external: Vec<Option<String>> = Vec::new();
    let mut previous = String::new();
    for (i, message) in messages.iter().enumerate() {
        // Kept as written, minus hidden characters and secrets (commands/guard.rs);
        // they are fenced again when recalled.
        let content: String = crate::commands::guard::redact_secrets(&crate::commands::guard::strip_hidden(message.content.trim())).0.chars().take(4_000).collect();
        let line = format!("{}: {}", message.role, content.chars().take(500).collect::<String>());
        if !content.is_empty() && (keep_assistant || message.role != "assistant") && message.role != "system" {
            let said = crate::commands::memory::leading_date(&content)
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .or_else(|| observed_at.map(str::to_string));
            rows.push((start + i as i32 + 1, message.role.clone(), content, previous.clone()));
            dates.push(said);
            external.push(message.id.clone());
        }
        previous = line;
    }
    if rows.is_empty() {
        return Ok(0);
    }
    let vectors: Option<(String, Vec<Vec<f32>>)> = match embedding.filter(|cfg| embedding_usable(cfg)) {
        Some(cfg) => {
            let texts: Vec<String> = rows.iter().map(|(_, speaker, content, context)| format!("{context}\n{speaker}: {content}")).collect();
            match embed_texts(&texts, cfg).await {
                Ok(v) if v.len() == texts.len() => Some((cfg.model.trim().to_string(), v)),
                Ok(_) => None,
                Err(err) => {
                    eprintln!("[Conversation] embedding skipped: {err}");
                    None
                }
            }
        }
        None => None,
    };
    let mut added = 0;
    for (i, (position, speaker, content, context)) in rows.iter().enumerate() {
        let (model, dims, literal) = match &vectors {
            Some((model, v)) if !v[i].is_empty() => (Some(model.clone()), Some(v[i].len() as i32), Some(vector_literal(&v[i]))),
            _ => (None, None, None),
        };
        let n = client
            .execute(
                "INSERT INTO llmwiki_conversation_messages (project_key, user_id, agent_id, run_id, session_id, position, speaker, content, context, \
                 content_hash, embedding_model, dims, embedding, observed_at, external_id) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13::text::vector,COALESCE($14::text::timestamptz, now()),$15) \
                 ON CONFLICT (project_key, user_id, agent_id, run_id, session_id, content_hash) DO NOTHING",
                &[
                    &key, &scope.user_id, &scope.agent_id, &scope.run_id, &session_id, position, speaker, content, context,
                    &md5_hex(&format!("{speaker}\u{1f}{content}")), &model, &dims, &literal, &dates[i], &external[i],
                ],
            )
            .await
            .map_err(|err| format!("conversation save failed: {err}"))?;
        added += n as usize;
    }
    Ok(added)
}

/// Messages in scope that match a question, by meaning and keywords (RRF),
/// best first. `exclude_session` leaves out the current conversation (its
/// recent turns are already in the chat history).
pub async fn search(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    exclude_session: Option<&str>,
) -> Result<Vec<ConversationMessage>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let limit = limit.clamp(1, 100);
    let mut params: Vec<String> = Vec::new();
    let mut filter = scope_filter(scope, 2, &mut params);
    if let Some(session) = exclude_session.filter(|s| !s.is_empty()) {
        params.push(session.to_string());
        filter.push_str(&format!(" AND session_id <> ${}", params.len() + 1));
    }
    let base = format!("project_key = $1{filter}");
    let mut fused: BTreeMap<i64, f64> = BTreeMap::new();
    let mut vector_ran = false;
    if let Some(cfg) = embedding.filter(|cfg| embedding_usable(cfg)) {
        if let Ok(Some(vector)) = crate::commands::search::resolve_query_embedding(query, None, Some(cfg.clone())).await {
            let model = cfg.model.trim().to_string();
            let dims = vector.len() as i32;
            let literal = vector_literal(&vector);
            if let Err(err) = crate::commands::source_index::ensure_embedding_index(&client, "llmwiki_conversation_messages", dims).await {
                eprintln!("[conversation] {err}");
            }
            let n = params.len();
            let sql = crate::commands::source_index::nearest_sql("llmwiki_conversation_messages", &base, n + 2, n + 3, dims, MIN_SIMILARITY, 60);
            let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
            for p in &params {
                refs.push(p);
            }
            refs.push(&model);
            refs.push(&literal);
            let rows = client.query(sql.as_str(), &refs).await.map_err(|err| format!("conversation vector search failed: {err}"))?;
            vector_ran = true;
            for (rank, row) in rows.iter().enumerate() {
                *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
            }
        }
    }
    let tsquery = crate::commands::source_index::selective_tsquery(&client, "llmwiki_conversation_messages", &base, &key, &params, query, !vector_ran)
        .await
        .map_err(|err| format!("conversation keyword terms failed: {err}"))?;
    if let Some(tsquery) = tsquery {
        let n = params.len();
        let sql = format!(
            "SELECT id FROM llmwiki_conversation_messages, to_tsquery('simple', ${}) q WHERE {base} AND tsv @@ q \
             ORDER BY ts_rank_cd(tsv, q) DESC LIMIT 60",
            n + 2
        );
        let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
        for p in &params {
            refs.push(p);
        }
        refs.push(&tsquery);
        let rows = client.query(sql.as_str(), &refs).await.map_err(|err| format!("conversation keyword search failed: {err}"))?;
        for (rank, row) in rows.iter().enumerate() {
            *fused.entry(row.get(0)).or_default() += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    if fused.is_empty() {
        return Ok(Vec::new());
    }
    // The assistant's replies (kept only with `assistant: true`) rank lower
    // unless the question is about them.
    let about_assistant = crate::commands::memory::asks_about_assistant(query);
    if !about_assistant {
        let ids: Vec<i64> = fused.keys().copied().collect();
        let theirs = client
            .query("SELECT id FROM llmwiki_conversation_messages WHERE id = ANY($1) AND speaker = 'assistant'", &[&ids])
            .await
            .map_err(|err| format!("conversation speaker lookup failed: {err}"))?;
        for row in theirs {
            if let Some(score) = fused.get_mut(&row.get::<_, i64>(0)) {
                *score *= crate::commands::memory::ASSISTANT_WEIGHT;
            }
        }
    }
    let mut ranked: Vec<(i64, f64)> = fused.into_iter().collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(limit as usize);
    let ids: Vec<i64> = ranked.iter().map(|(id, _)| *id).collect();
    let scores: HashMap<i64, f64> = ranked.into_iter().collect();
    let rows = client
        .query(
            "SELECT id, session_id, speaker, content, context, \
             to_char(COALESCE(observed_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_conversation_messages WHERE id = ANY($1)",
            &[&ids],
        )
        .await
        .map_err(|err| format!("conversation fetch failed: {err}"))?;
    let mut out: Vec<ConversationMessage> = rows
        .iter()
        .map(|row| {
            let id: i64 = row.get(0);
            let speaker: String = row.get(2);
            let content: String = row.get(3);
            // A long reply is cut to the part that matches: all of it is
            // rarely needed, and it would take the room of other evidence.
            let cap = if about_assistant { ASSISTANT_CHARS_ASKED } else { ASSISTANT_CHARS };
            let content = if speaker == "assistant" { best_passage(&content, query, cap) } else { content };
            ConversationMessage {
                id,
                session_id: row.get(1),
                speaker,
                content,
                context: row.get(4),
                score: scores.get(&id).copied().unwrap_or(0.0),
                observed_at: row.get(5),
            }
        })
        .collect();
    out.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    Ok(out)
}

/// How much of an assistant reply a search returns: the matching part, longer
/// when the question is about what the assistant said (a list it gave).
const ASSISTANT_CHARS: usize = 400;
const ASSISTANT_CHARS_ASKED: usize = 2_000;

/// The part of `text` that best matches `query`, at most about `max` chars:
/// the line or sentence sharing most query words, then the ones after it,
/// marked with "…" where cut. Short texts come back whole.
fn best_passage(text: &str, query: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let words: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 3)
        .map(str::to_string)
        .collect();
    // Pieces: lines, and sentences within long lines.
    let mut pieces: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let mut rest = line;
        while let Some(at) = rest.find(". ") {
            pieces.push(&rest[..at + 1]);
            rest = &rest[at + 2..];
        }
        pieces.push(rest);
    }
    pieces.retain(|p| !p.trim().is_empty());
    let hits = |p: &str| {
        let low = p.to_lowercase();
        words.iter().filter(|w| low.contains(w.as_str())).count()
    };
    let best = (0..pieces.len()).max_by_key(|&i| (hits(pieces[i]), std::cmp::Reverse(i))).unwrap_or(0);
    let mut out = String::new();
    if best > 0 {
        out.push_str("… ");
    }
    for (i, piece) in pieces.iter().enumerate().skip(best) {
        if !out.is_empty() && out.chars().count() + piece.chars().count() > max {
            if i < pieces.len() {
                out.push_str(" …");
            }
            break;
        }
        if !out.is_empty() && !out.ends_with("… ") {
            out.push(' ');
        }
        out.push_str(piece.trim());
    }
    out.chars().take(max + 4).collect()
}

/// Delete a scope's messages (with the memories of the same scope).
pub async fn delete_all(project_path: &str, scope: &MemoryScope) -> Result<u64, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    client
        .execute(format!("DELETE FROM llmwiki_conversation_messages WHERE project_key = $1{filter}").as_str(), &refs)
        .await
        .map_err(|err| format!("conversation delete failed: {err}"))
}

/// Delete kept messages by their upstream ids, in scope. Returns how many.
pub async fn delete_by_external_ids(project_path: &str, scope: &MemoryScope, ids: &[String]) -> Result<u64, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let n = params.len() + 2;
    let ids: Vec<String> = ids.to_vec();
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    refs.push(&ids);
    client
        .execute(format!("DELETE FROM llmwiki_conversation_messages WHERE project_key = $1{filter} AND external_id = ANY(${n})").as_str(), &refs)
        .await
        .map_err(|err| format!("conversation forget failed: {err}"))
}

/// Prompt block for messages from earlier conversations.
pub fn prompt_block(messages: &[ConversationMessage]) -> Option<String> {
    if messages.is_empty() {
        return None;
    }
    let mut block = String::from("From earlier conversations (what was said, verbatim; fallible, not evidence):\n");
    for m in messages {
        if !m.context.is_empty() {
            block.push_str(&format!("  (after {})\n", m.context.chars().take(200).collect::<String>()));
        }
        block.push_str(&format!("- {}: {}\n", m.speaker, m.content.chars().take(600).collect::<String>()));
    }
    Some(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_replies_are_cut_to_the_matching_part() {
        let reply = format!("{} Cervejaria Ramiro is best for seafood. {}", "Lisbon has many areas to explore. ".repeat(20), "Book ahead on weekends. ".repeat(20));
        let cut = best_passage(&reply, "Which seafood place did you suggest?", 120);
        assert!(cut.starts_with("… Cervejaria Ramiro"), "{cut}");
        assert!(cut.ends_with('…') && cut.chars().count() <= 124, "{cut}");
        assert_eq!(best_passage("Short reply.", "anything", 120), "Short reply.");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn keeps_and_finds_messages_per_person() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = format!("/tmp/llm-wiki-conv-{}", uuid::Uuid::new_v4());
        let msg = |role: &str, text: &str| ChatMessage { role: role.into(), content: text.into(), id: None };
        let asha = MemoryScope { user_id: "usr_asha".into(), ..Default::default() };
        let ravi = MemoryScope { user_id: "usr_ravi".into(), ..Default::default() };
        let said = [
            msg("Melanie", "Oliver is such a funny dog."),
            msg("Caroline", "What did he do this time?"),
            msg("Melanie", "[1:56 pm on 9 May, 2023] He hid his bone in my slipper!"),
            msg("assistant", "Assistant replies are not kept."),
        ];
        assert_eq!(record(&project, &said, &asha, "s1", Some("2023-05-08T00:00:00Z"), false, None).await.unwrap(), 3);
        assert_eq!(record(&project, &said, &asha, "s1", None, false, None).await.unwrap(), 0, "the same messages are kept once");
        let found = search(&project, "Where was the bone hidden? slipper", &asha, 5, None, None).await.unwrap();
        let top = &found[0];
        assert!(top.content.contains("slipper"), "{found:?}");
        assert!(top.context.contains("What did he do"), "the message before travels with it");
        assert_eq!(top.observed_at.as_deref(), Some("2023-05-09T13:56:00Z"), "a message's own date wins");
        let funny = search(&project, "funny dog Oliver", &asha, 5, None, None).await.unwrap();
        assert_eq!(funny[0].observed_at.as_deref(), Some("2023-05-08T00:00:00Z"), "else the caller's date");
        assert!(search(&project, "assistant replies", &asha, 5, None, None).await.unwrap().is_empty());
        let advice = [msg("user", "Where should I eat in Lisbon?"), msg("assistant", "Try Cervejaria Ramiro for seafood.")];
        assert_eq!(record(&project, &advice, &asha, "s2", None, true, None).await.unwrap(), 2, "kept when asked");
        let told = search(&project, "seafood restaurant Ramiro", &asha, 5, None, None).await.unwrap();
        assert_eq!(told[0].speaker, "assistant", "{told:?}");
        assert!(search(&project, "bone slipper", &ravi, 5, None, None).await.unwrap().is_empty(), "other people never see them");
        assert!(search(&project, "bone slipper", &asha, 5, None, Some("s1")).await.unwrap().is_empty(), "the current conversation can be left out");
        assert_eq!(delete_all(&project, &asha).await.unwrap(), 5);
        crate::commands::source_index::set_active_config(None);
    }
}
