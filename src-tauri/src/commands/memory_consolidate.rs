//! Background consolidation of memory (plans/memory-graph-research.md, step 4),
//! in the spirit of "sleep-time" agents: work that keeps memory tidy runs
//! between conversations, never while someone waits for an answer.
//!
//! One run over a project:
//! 1. **Links:** memories without graph links get them (`memory_graph::link_existing`).
//! 2. **Duplicates:** a current memory that says what a newer one in the same
//!    scope says (cosine ≥ `MERGE_SIMILARITY`, or the same words) is closed,
//!    replaced by the newer one. History keeps both.
//! 3. **Profiles:** cached profiles older than their scope's memories are
//!    rebuilt, at most `max_profiles` per run. Only scopes whose profile was
//!    asked for before are rebuilt, so no model calls are made for nobody.
//! 4. **Shared proposals:** opt-in, `auto_share_users` ≥ 2. When that many
//!    different people independently hold the same private memory, a shared
//!    copy is proposed for an editor to approve. Off by default, because the
//!    proposal shows the reviewer what those people said.
//!
//! Each run's report is kept in `llmwiki_memory_consolidations`. The server
//! runs it every `LLM_WIKI_MEMORY_CONSOLIDATE_MINUTES` (default 60, 0 = off)
//! for projects whose memories changed, and `POST …/memories/consolidate`
//! runs it now.

use std::collections::BTreeSet;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use tokio_postgres::Client;

use crate::agent::provider::LlmConfig;
use crate::commands::memory::{self, MemoryScope, NewMemory};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, project_key};

/// Two memories this similar in one scope say the same thing.
const MERGE_SIMILARITY: f64 = 0.95;
/// Memories compared per run (the most recently changed).
const RECENT_MEMORIES: i64 = 2_000;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_memory_consolidations (
    project_key text        PRIMARY KEY,
    last_run    timestamptz NOT NULL DEFAULT now(),
    report      jsonb       NOT NULL DEFAULT '{}'::jsonb
);
"#;

#[derive(Debug, Clone)]
pub struct ConsolidateOptions {
    pub max_profiles: usize,
    /// Propose a shared memory when this many people hold the same one (None: off).
    pub auto_share_users: Option<usize>,
}

impl Default for ConsolidateOptions {
    fn default() -> Self {
        Self { max_profiles: 20, auto_share_users: auto_share_from_env() }
    }
}

/// `LLM_WIKI_MEMORY_AUTO_SHARE=3`: propose shared memories held by 3 people (≥ 2).
fn auto_share_from_env() -> Option<usize> {
    std::env::var("LLM_WIKI_MEMORY_AUTO_SHARE").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n >= 2)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConsolidateReport {
    pub linked: usize,
    pub merged: usize,
    pub profiles_rebuilt: usize,
    pub share_proposals: usize,
    pub took_ms: u128,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

async fn ensure_schema(client: &Client) -> Result<(), String> {
    memory::ensure_schema(client).await?;
    crate::commands::source_index::ensure_once(client, "memory_consolidate", SCHEMA_SQL)
        .await
        .map_err(|err| format!("consolidation schema: {err}"))
}

/// Consolidate one project's memory. Steps that fail are reported, not fatal.
pub async fn consolidate(
    project_path: &str,
    llm: Option<&LlmConfig>,
    embedding: Option<&SearchEmbeddingConfig>,
    opts: &ConsolidateOptions,
) -> Result<ConsolidateReport, String> {
    let started = Instant::now();
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let mut report = ConsolidateReport::default();
    match crate::commands::memory_graph::link_existing(project_path, 100_000).await {
        Ok(n) => report.linked = n,
        Err(err) => report.errors.push(format!("links: {err}")),
    }
    match merge_duplicates(&client, &key).await {
        Ok(n) => report.merged = n,
        Err(err) => report.errors.push(format!("duplicates: {err}")),
    }
    if let Some(llm) = llm {
        match refresh_profiles(&client, project_path, &key, llm, opts.max_profiles).await {
            Ok((n, errors)) => {
                report.profiles_rebuilt = n;
                report.errors.extend(errors);
            }
            Err(err) => report.errors.push(format!("profiles: {err}")),
        }
    }
    if let Some(users) = opts.auto_share_users {
        match propose_shared(&client, &key, users, embedding).await {
            Ok(n) => report.share_proposals = n,
            Err(err) => report.errors.push(format!("shared proposals: {err}")),
        }
    }
    report.took_ms = started.elapsed().as_millis();
    let json = serde_json::to_value(&report).unwrap_or(Value::Null).to_string();
    client
        .execute(
            "INSERT INTO llmwiki_memory_consolidations (project_key, last_run, report) VALUES ($1, now(), $2::text::jsonb) \
             ON CONFLICT (project_key) DO UPDATE SET last_run = now(), report = EXCLUDED.report",
            &[&key, &json],
        )
        .await
        .map_err(|err| format!("consolidation report: {err}"))?;
    Ok(report)
}

/// Close current memories that a newer one in the same scope repeats.
async fn merge_duplicates(client: &Client, key: &str) -> Result<usize, String> {
    let rows = client
        .query(
            "SELECT m.id, d.id FROM (SELECT * FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
                 ORDER BY updated_at DESC LIMIT $2) m \
             CROSS JOIN LATERAL ( \
                 SELECT o.id FROM llmwiki_memories o WHERE o.project_key = m.project_key AND o.valid_to IS NULL AND o.status = 'active' \
                 AND o.id < m.id AND o.visibility = m.visibility AND o.user_id = m.user_id AND o.agent_id = m.agent_id AND o.run_id = m.run_id \
                 AND (lower(regexp_replace(o.content, '[^[:alnum:]]+', ' ', 'g')) = lower(regexp_replace(m.content, '[^[:alnum:]]+', ' ', 'g')) \
                      OR (o.embedding_model = m.embedding_model AND o.dims = m.dims \
                          AND 1 - (o.embedding::text::vector <=> m.embedding::text::vector) >= $3)) \
                 ORDER BY o.id LIMIT 1) d",
            &[&key, &RECENT_MEMORIES, &MERGE_SIMILARITY],
        )
        .await
        .map_err(|err| format!("duplicate scan: {err}"))?;
    let mut closed: BTreeSet<i64> = BTreeSet::new();
    for row in &rows {
        let (newer, older): (i64, i64) = (row.get(0), row.get(1));
        if closed.contains(&newer) || closed.contains(&older) {
            continue;
        }
        memory::close_memory(client, key, older, Some(newer), "consolidation").await?;
        memory::record(client, key, newer, "MERGE", None, None, "consolidation").await?;
        closed.insert(older);
    }
    Ok(closed.len())
}

/// Rebuild cached profiles whose scope's memories changed since they were built.
async fn refresh_profiles(client: &Client, project_path: &str, key: &str, llm: &LlmConfig, max: usize) -> Result<(usize, Vec<String>), String> {
    let rows = client
        .query(
            "SELECT p.user_id, p.agent_id, p.run_id FROM llmwiki_memory_profiles p WHERE p.project_key = $1 AND EXISTS ( \
                 SELECT 1 FROM llmwiki_memories m WHERE m.project_key = p.project_key AND m.updated_at > p.built_at \
                 AND (p.user_id = '' OR m.user_id = p.user_id) AND (p.agent_id = '' OR m.agent_id = p.agent_id) \
                 AND (p.run_id = '' OR m.run_id = p.run_id)) \
             ORDER BY p.built_at LIMIT $2",
            &[&key, &(max as i64)],
        )
        .await
        .map_err(|err| format!("stale profiles: {err}"))?;
    let mut rebuilt = 0;
    let mut errors = Vec::new();
    for row in &rows {
        let scope = MemoryScope { user_id: row.get(0), agent_id: row.get(1), run_id: row.get(2) };
        match crate::commands::memory_profile::profile(project_path, &scope, Some(llm), false).await {
            Ok(p) if !p.cached => rebuilt += 1,
            Ok(_) => {}
            Err(err) => errors.push(format!("profile {}: {err}", scope.user_id)),
        }
    }
    Ok((rebuilt, errors))
}

/// Propose shared copies of private memories that `users` different people hold.
async fn propose_shared(client: &Client, key: &str, users: usize, embedding: Option<&SearchEmbeddingConfig>) -> Result<usize, String> {
    let rows = client
        .query(
            "SELECT m.id, m.content, m.kind, m.user_id, m.agent_id, array_agg(DISTINCT o.user_id), array_agg(DISTINCT o.id) \
             FROM (SELECT * FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
                   AND visibility = 'private' AND user_id <> '' ORDER BY updated_at DESC LIMIT $2) m \
             JOIN llmwiki_memories o ON o.project_key = m.project_key AND o.valid_to IS NULL AND o.status = 'active' \
                  AND o.visibility = 'private' AND o.user_id <> m.user_id AND o.user_id <> '' \
                  AND o.embedding_model = m.embedding_model AND o.dims = m.dims \
                  AND 1 - (o.embedding::text::vector <=> m.embedding::text::vector) >= $3 \
             GROUP BY m.id, m.content, m.kind, m.user_id, m.agent_id",
            &[&key, &RECENT_MEMORIES, &0.92_f64],
        )
        .await
        .map_err(|err| format!("shared candidates: {err}"))?;
    let mut proposed = 0;
    let mut covered: BTreeSet<i64> = BTreeSet::new();
    for row in &rows {
        let id: i64 = row.get(0);
        let others: Vec<String> = row.get(5);
        let other_ids: Vec<i64> = row.get(6);
        if covered.contains(&id) || others.len() + 1 < users {
            continue;
        }
        covered.insert(id);
        covered.extend(other_ids.iter().copied());
        let mut metadata = serde_json::Map::new();
        let mut held_by = others.clone();
        held_by.push(row.get(3));
        metadata.insert("autoShared".into(), Value::from(other_ids.iter().copied().chain([id]).collect::<Vec<_>>()));
        metadata.insert("heldBy".into(), Value::from(held_by.len()));
        let input = NewMemory {
            content: row.get(1),
            kind: Some(row.get(2)),
            origin: Some("agent_inferred".to_string()),
            scope: MemoryScope { user_id: row.get(3), agent_id: row.get(4), run_id: String::new() },
            metadata: Some(Value::Object(metadata)),
            status: Some("proposed".to_string()),
            visibility: Some("shared".to_string()),
            ..Default::default()
        };
        // An existing shared memory of the same thing absorbs it (UPDATE).
        let event = memory::add_with_client(client, key, input, embedding).await?;
        if event.event == "PROPOSE" || event.event == "ADD" {
            proposed += 1;
        }
    }
    Ok(proposed)
}

/// Projects whose memories changed since their last consolidation (or never ran).
pub async fn due_projects(limit: i64) -> Result<Vec<String>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(
            "SELECT m.project_key FROM llmwiki_memories m LEFT JOIN llmwiki_memory_consolidations c ON c.project_key = m.project_key \
             GROUP BY m.project_key, c.last_run HAVING c.last_run IS NULL OR max(m.updated_at) > c.last_run \
             ORDER BY max(m.updated_at) DESC LIMIT $1",
            &[&limit],
        )
        .await
        .map_err(|err| format!("due projects: {err}"))?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// The last report per project, for status screens.
pub async fn last_report(project_path: &str) -> Result<Option<(String, Value)>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let row = client
        .query_opt(
            "SELECT to_char(last_run AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), report::text FROM llmwiki_memory_consolidations WHERE project_key = $1",
            &[&project_key(project_path)],
        )
        .await
        .map_err(|err| format!("consolidation report read: {err}"))?;
    Ok(row.map(|r| (r.get(0), serde_json::from_str(r.get::<_, &str>(1)).unwrap_or(Value::Null))))
}

/// Minutes between scheduled runs (`LLM_WIKI_MEMORY_CONSOLIDATE_MINUTES`, default 60; 0 = off).
pub fn interval_minutes() -> u64 {
    std::env::var("LLM_WIKI_MEMORY_CONSOLIDATE_MINUTES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_share_is_off_unless_two_or_more() {
        std::env::remove_var("LLM_WIKI_MEMORY_AUTO_SHARE");
        assert_eq!(auto_share_from_env(), None);
        std::env::set_var("LLM_WIKI_MEMORY_AUTO_SHARE", "1");
        assert_eq!(auto_share_from_env(), None);
        std::env::set_var("LLM_WIKI_MEMORY_AUTO_SHARE", "3");
        assert_eq!(auto_share_from_env(), Some(3));
        std::env::remove_var("LLM_WIKI_MEMORY_AUTO_SHARE");
    }

    /// Duplicates merge, links are backfilled, shared proposals appear only
    /// when enough people hold the same memory, and reports are kept.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn consolidation_against_postgres() {
        use crate::commands::memory::{add_memory, list_memories, list_shared};
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let project = std::env::temp_dir().join(format!("llm-wiki-consolidate-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let scope = |u: &str| MemoryScope { user_id: u.into(), ..Default::default() };
        let add = |content: &str, user: &str| NewMemory { content: content.into(), scope: scope(user), ..Default::default() };

        // Two memories that say the same thing, written as separate rows
        // (as a crash between the duplicate check and the insert could leave).
        let first = add_memory(&project, add("Asha prefers morning meetings", "asha"), Some(&embedding)).await.unwrap();
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let copy: i64 = client
            .query_one(
                "INSERT INTO llmwiki_memories (project_key, user_id, content, embedding_model, dims, embedding, entities) \
                 SELECT project_key, user_id, content || '.', embedding_model, dims, embedding, entities FROM llmwiki_memories WHERE id = $1 RETURNING id",
                &[&first.id],
            )
            .await
            .unwrap()
            .get(0);
        for user in ["asha", "ravi", "meera"] {
            add_memory(&project, add("The office wifi password rotates every Monday", user), Some(&embedding)).await.unwrap();
        }
        let opts = ConsolidateOptions { max_profiles: 0, auto_share_users: Some(4) };
        let report = consolidate(&project, None, Some(&embedding), &opts).await.unwrap();
        assert_eq!(report.merged, 1, "{report:?}");
        assert_eq!(report.share_proposals, 0, "three people is fewer than four");
        assert!(report.linked >= 1, "the inserted copy had no links: {report:?}");
        let current = list_memories(&project, &scope("asha"), 50, false).await.unwrap();
        assert!(current.iter().any(|m| m.id == copy) && current.iter().all(|m| m.id != first.id), "the newer one stays");

        let opts = ConsolidateOptions { max_profiles: 0, auto_share_users: Some(3) };
        let report = consolidate(&project, None, Some(&embedding), &opts).await.unwrap();
        assert_eq!((report.merged, report.share_proposals), (0, 1), "{report:?}");
        let proposals = list_shared(&project, "proposed", 10).await.unwrap();
        assert_eq!(proposals.len(), 1);
        assert!(proposals[0].content.contains("wifi"));
        assert_eq!(consolidate(&project, None, Some(&embedding), &opts).await.unwrap().share_proposals, 0, "proposed once");
        assert!(last_report(&project).await.unwrap().is_some());
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
    }
}
