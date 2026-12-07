//! A person's profile: their current memories folded into one short summary
//! (who they are, work, people, standing preferences, plans, recent events).
//!
//! Memories only grow; the profile is the consolidated view of them. It is
//! built by the LLM from the current (not replaced, not expired) memories in
//! a scope and cached with a fingerprint of those memories, so it is rebuilt
//! on the next read after any memory in the scope is added, replaced,
//! edited or deleted, and never otherwise.

use serde::Serialize;
use tokio_postgres::Client;

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::commands::memory::{self, human_day, scope_filter, Memory, MemoryScope};
use crate::commands::source_index::{active_client, project_key};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_memory_profiles (
    project_key  text        NOT NULL,
    user_id      text        NOT NULL DEFAULT '',
    agent_id     text        NOT NULL DEFAULT '',
    run_id       text        NOT NULL DEFAULT '',
    content      text        NOT NULL,
    memory_count integer     NOT NULL DEFAULT 0,
    fingerprint  text        NOT NULL,
    built_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, user_id, agent_id, run_id)
);
"#;

/// Memories read into one profile (newest first).
const MAX_PROFILE_MEMORIES: i64 = 300;

const PROFILE_SYSTEM: &str = "You keep a short profile of the person (or people) described by the memories below, \
so an assistant can be useful to them without searching. Write Markdown with these sections, skipping empty ones: \
**Who**, **Work and projects**, **People**, **Preferences and standing instructions**, **Plans**, **Recent events**. \
Leave out a section with nothing in it (never write \"None\"), and add no title.\n\
- Only what the memories say. Never invent.\n\
- When memories disagree, the newer one (later date) is current; mention a change only when it matters (\"moved from Acme to Globex in March 2024\").\n\
- Give absolute dates as written in the memories (\"7 May 2023\").\n\
- Preferences and corrections are instructions: keep their wording.\n\
- At most 250 words.";

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryProfile {
    /// Markdown; empty when the scope has no memories.
    pub content: String,
    pub memory_count: i32,
    pub built_at: String,
    /// True when served from the cache (no memory changed since it was built).
    pub cached: bool,
}

async fn ensure_schema(client: &Client) -> Result<(), String> {
    crate::commands::source_index::ensure_once(&client, "memory_profile", SCHEMA_SQL).await.map_err(|err| format!("memory profile schema: {err}"))
}

/// Which memories the profile covers, as a comparable string: how many are
/// current, and the newest change among them.
async fn fingerprint(client: &Client, key: &str, scope: &MemoryScope) -> Result<(String, i32), String> {
    let mut params: Vec<String> = Vec::new();
    let filter = scope_filter(scope, 2, &mut params);
    let sql = format!(
        "SELECT count(*)::int4, COALESCE(max(updated_at)::text, ''), COALESCE(max(id), 0)::int8, \
         COALESCE((SELECT max(at)::text FROM llmwiki_memory_history WHERE project_key = $1), '') \
         FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
         AND (expires_at IS NULL OR expires_at > now()){filter}"
    );
    let mut refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&key];
    for p in &params {
        refs.push(p);
    }
    let row = client.query_one(sql.as_str(), &refs).await.map_err(|err| format!("memory profile fingerprint: {err}"))?;
    let count: i32 = row.get(0);
    let newest: String = row.get(1);
    let max_id: i64 = row.get(2);
    // A deletion leaves only a history event, so the history clock counts too.
    let history: String = row.get(3);
    Ok((format!("{count}|{newest}|{max_id}|{history}"), count))
}

fn scope_columns(scope: &MemoryScope) -> (String, String, String) {
    (scope.user_id.trim().to_string(), scope.agent_id.trim().to_string(), scope.run_id.trim().to_string())
}

/// The prompt listing memories by kind, each with the date it became true.
pub(crate) fn profile_prompt(memories: &[Memory]) -> String {
    let mut prompt = String::from(
        "Memories (kind, date, text). \"since\" is when it became true; \"said\" is only when the person said it, \
         so do not present it as when something happened:\n",
    );
    for m in memories {
        // An event date differs from when it was said; otherwise only the saying is dated.
        let date = match (m.valid_from.as_deref(), m.observed_at.as_deref()) {
            (Some(from), Some(said)) if from.get(..10) != said.get(..10) => format!("since {}", human_day(from)),
            (_, Some(said)) => format!("said {}", human_day(said)),
            (Some(from), None) => format!("since {}", human_day(from)),
            (None, None) => String::new(),
        };
        prompt.push_str(&format!("- [{}] [{date}] {}\n", m.kind.replace('_', " "), m.content));
    }
    prompt.push_str("\nProfile:");
    prompt
}

/// Drop a leading title and any section the model filled with "None" (or
/// left empty): models follow "skip empty sections" unreliably.
pub(crate) fn tidy_profile(text: &str) -> String {
    let empty = |body: &str| {
        let words = body.trim().trim_matches(|c: char| c == '-' || c == '*' || c == '.' || c.is_whitespace()).to_lowercase();
        let filler = ["none", "none specified", "n/a", "not specified", "nothing", "unknown"].contains(&words.as_str())
            // "No specific plans mentioned.", "None mentioned", "Not mentioned in the memories."
            || (words.split_whitespace().count() <= 8
                && (words.starts_with("no ") || words.starts_with("none") || words.starts_with("not "))
                && (words.contains("mention") || words.contains("specified") || words.contains("known") || words.contains("recorded")));
        words.is_empty() || filler
    };
    // Sections start at a bold heading line ("**Who**").
    let mut sections: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if sections.is_empty() && trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with("**") && trimmed.trim_end_matches(':').ends_with("**") {
            sections.push((trimmed.to_string(), String::new()));
        } else if let Some((heading, rest)) = inline_heading(trimmed) {
            // "**Plans** No specific plans mentioned." — heading and body on one line.
            sections.push((heading.to_string(), format!("{rest}\n")));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push_str(line.trim_end());
            body.push('\n');
        } else if !trimmed.is_empty() {
            sections.push((String::new(), format!("{}\n", line.trim_end())));
        }
    }
    sections
        .into_iter()
        .filter(|(_, body)| !empty(body))
        .map(|(heading, body)| if heading.is_empty() { body.trim().to_string() } else { format!("{heading}\n{}", body.trim()) })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// "**Who** Caroline, analyst" → ("**Who**", "Caroline, analyst").
fn inline_heading(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("**")?;
    let close = rest.find("**")? + 4;
    let (heading, body) = line.split_at(close);
    let body = body.trim_start_matches(':').trim();
    (!body.is_empty()).then_some((heading.trim_end_matches(':'), body))
}

/// The profile for `scope`, rebuilt with `llm` when its memories changed (or
/// when `refresh`). Without an LLM, a cached profile is still served.
pub async fn profile(project_path: &str, scope: &MemoryScope, llm: Option<&LlmConfig>, refresh: bool) -> Result<MemoryProfile, String> {
    // Listing creates the memory tables on a fresh database.
    let memories = memory::list_memories(project_path, scope, MAX_PROFILE_MEMORIES, false).await?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let (print, count) = fingerprint(&client, &key, scope).await?;
    let (user_id, agent_id, run_id) = scope_columns(scope);
    let cached = client
        .query_opt(
            "SELECT content, memory_count, to_char(built_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), fingerprint \
             FROM llmwiki_memory_profiles WHERE project_key = $1 AND user_id = $2 AND agent_id = $3 AND run_id = $4",
            &[&key, &user_id, &agent_id, &run_id],
        )
        .await
        .map_err(|err| format!("memory profile read: {err}"))?;
    if let Some(row) = &cached {
        let same = row.get::<_, String>(3) == print;
        if same && !refresh || llm.is_none() {
            return Ok(MemoryProfile { content: row.get(0), memory_count: row.get(1), built_at: row.get(2), cached: true });
        }
    }
    let content = if memories.is_empty() {
        String::new()
    } else {
        let llm = llm.ok_or("Configure an LLM to build memory profiles")?;
        tidy_profile(&LlmClient::new(llm.clone())?.generate_text(PROFILE_SYSTEM, &profile_prompt(&memories), &[]).await?)
    };
    let row = client
        .query_one(
            "INSERT INTO llmwiki_memory_profiles (project_key, user_id, agent_id, run_id, content, memory_count, fingerprint, built_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7, now()) ON CONFLICT (project_key, user_id, agent_id, run_id) DO UPDATE \
             SET content = EXCLUDED.content, memory_count = EXCLUDED.memory_count, fingerprint = EXCLUDED.fingerprint, built_at = now() \
             RETURNING to_char(built_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
            &[&key, &user_id, &agent_id, &run_id, &content, &count, &print],
        )
        .await
        .map_err(|err| format!("memory profile save: {err}"))?;
    Ok(MemoryProfile { content, memory_count: count, built_at: row.get(0), cached: false })
}

/// Forget cached profiles in a scope (with its memories, on delete-all).
pub async fn delete_profiles(project_path: &str, scope: &MemoryScope) -> Result<(), String> {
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
        .execute(format!("DELETE FROM llmwiki_memory_profiles WHERE project_key = $1{filter}").as_str(), &refs)
        .await
        .map_err(|err| format!("memory profile delete: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_lists_kind_date_and_text() {
        let m = Memory {
            id: 1, content: "Caroline works at Globex".into(), kind: "project_context".into(), origin: "agent_inferred".into(),
            user_id: String::new(), agent_id: String::new(), run_id: String::new(), quote: String::new(),
            session_id: String::new(), confidence: 0.6, metadata: serde_json::Value::Null, created_at: String::new(),
            updated_at: String::new(), observed_at: None, valid_from: Some("2024-03-01T00:00:00Z".into()), valid_to: None,
            expires_at: None, replaced_by: None, last_accessed_at: None, access_count: 0, entities: vec![], status: "active".into(), visibility: "private".into(), team: String::new(), score: None,
        };
        let prompt = profile_prompt(std::slice::from_ref(&m));
        assert!(prompt.contains("- [project context] [since 1 March 2024] Caroline works at Globex"), "{prompt}");
        let said_only = Memory { observed_at: Some("2026-12-03T10:00:00Z".into()), valid_from: Some("2026-12-03T10:00:00Z".into()), ..m.clone() };
        assert!(profile_prompt(&[said_only]).contains("[said 3 December 2026]"), "no event date: only when it was said");
        assert!(prompt.ends_with("Profile:"));
        assert!(PROFILE_SYSTEM.contains("newer one"));
    }

    #[test]
    fn empty_sections_and_titles_are_dropped() {
        let raw = "# Profile\n\n**Who**  \nCaroline  \n\n**Work and projects**  \n- Product manager at Globex.\n\n\
                   **Preferences and standing instructions**  \nNone  \n\n**Plans**  \nNone specified.\n\n**Recent events**\n- N/A";
        assert_eq!(tidy_profile(raw), "**Who**\nCaroline\n\n**Work and projects**\n- Product manager at Globex.");
        assert_eq!(tidy_profile("Plain text, no sections."), "Plain text, no sections.");
        assert_eq!(tidy_profile("**Plans**\nNone"), "");
        assert_eq!(
            tidy_profile("**Who** Caroline, shift lead Dana\n\n**Plans** No specific plans mentioned.\n\n**Recent events** Joined Globex."),
            "**Who**\nCaroline, shift lead Dana\n\n**Recent events**\nJoined Globex.",
        );
    }
}
