//! Background consolidation of memory (plans/memory-graph-research.md, step 4),
//! in the spirit of "sleep-time" agents: work that keeps memory tidy runs
//! between conversations, never while someone waits for an answer.
//!
//! One run over a project:
//! 0. **Embeddings:** memories stored without one (the embedding call failed
//!    when they were written) are embedded now, at most 500 a run.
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
//! 5. **Conflicts:** with a model configured, shared memories are checked
//!    against similar shared and private ones, at most `max_conflict_checks`
//!    pairs a run, each pair once. A contradiction is kept in
//!    `llmwiki_memory_conflicts` with both memories and a reason. One between
//!    two shared memories is the team's to see; one with a private memory only
//!    that memory's owner sees (`list_conflicts`), so nothing private leaks.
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
-- Pairs of memories checked for contradiction (conflict false: they agree).
-- viewer: '' for two shared memories, else the private memory's owner.
CREATE TABLE IF NOT EXISTS llmwiki_memory_conflicts (
    id          bigserial   PRIMARY KEY,
    project_key text        NOT NULL,
    a_id        bigint      NOT NULL,
    b_id        bigint      NOT NULL,
    viewer      text        NOT NULL DEFAULT '',
    conflict    boolean     NOT NULL,
    reason      text        NOT NULL DEFAULT '',
    status      text        NOT NULL DEFAULT 'open',
    checked_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (project_key, a_id, b_id)
);
-- b_key: set when b is in another store (the organisation's, `org:<id>`).
ALTER TABLE llmwiki_memory_conflicts ADD COLUMN IF NOT EXISTS b_key text NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS llmwiki_memory_conflicts_b ON llmwiki_memory_conflicts (b_key, b_id) WHERE b_key <> '';
"#;

/// Two memories at least this similar are checked for contradiction.
const CONFLICT_SIMILARITY: f64 = 0.75;

const CONFLICT_SYSTEM: &str = "You check pairs of statements from a team's memory. \
For each numbered pair, decide whether both cannot be true at the same time: they say different things about the same \
fact (a date, a number, a place, an owner, a decision). Different topics, added detail, or a change over time that one \
statement itself describes are not contradictions. Reply with JSON only: {\"conflicts\":[{\"pair\":1,\"reason\":\"one short sentence\"}]} \
listing only the pairs that contradict; {\"conflicts\":[]} when none do.";

#[derive(Debug, Clone)]
pub struct ConsolidateOptions {
    pub max_profiles: usize,
    /// Propose a shared memory when this many people hold the same one (None: off).
    pub auto_share_users: Option<usize>,
    /// Pairs checked for contradiction per run (0: off).
    pub max_conflict_checks: usize,
}

impl Default for ConsolidateOptions {
    fn default() -> Self {
        Self { max_profiles: 20, auto_share_users: auto_share_from_env(), max_conflict_checks: 40 }
    }
}

/// `LLM_WIKI_MEMORY_AUTO_SHARE=3`: propose shared memories held by 3 people (≥ 2).
fn auto_share_from_env() -> Option<usize> {
    std::env::var("LLM_WIKI_MEMORY_AUTO_SHARE").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| *n >= 2)
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConsolidateReport {
    pub reembedded: usize,
    pub linked: usize,
    pub merged: usize,
    pub profiles_rebuilt: usize,
    pub share_proposals: usize,
    pub conflicts_checked: usize,
    pub conflicts_found: usize,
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
    match memory::reembed_missing(&client, &key, embedding, 500).await {
        Ok(n) => report.reembedded = n,
        Err(err) => report.errors.push(format!("embeddings: {err}")),
    }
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
    if let Some(llm) = llm.filter(|_| opts.max_conflict_checks > 0) {
        match find_conflicts(&client, &key, llm, opts.max_conflict_checks).await {
            Ok((checked, found)) => {
                report.conflicts_checked = checked;
                report.conflicts_found = found;
            }
            Err(err) => report.errors.push(format!("conflicts: {err}")),
        }
        // Then the project's memories, people's and agents' alike, against
        // the organisation's and its teams' (rules an agent's lessons must not break).
        let org = crate::commands::memory_org::store_key(&crate::commands::memory_org::org_for_project(&client, project_path).await);
        match find_org_conflicts(&client, &key, &org, llm, opts.max_conflict_checks).await {
            Ok((checked, found)) => {
                report.conflicts_checked += checked;
                report.conflicts_found += found;
            }
            Err(err) => report.errors.push(format!("organisation conflicts: {err}")),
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
        // Everyone who holds it supports the shared copy (erasing one keeps it).
        client
            .execute(
                "UPDATE llmwiki_memories SET supporters = ARRAY(SELECT DISTINCT unnest(supporters || $2::text[])) WHERE id = $1",
                &[&event.id, &held_by],
            )
            .await
            .map_err(|err| format!("shared supporters: {err}"))?;
        if event.event == "PROPOSE" || event.event == "ADD" {
            proposed += 1;
        }
    }
    Ok(proposed)
}

/// Check unchecked pairs (a shared memory and a similar shared or private
/// one) for contradiction with one model call. Returns (checked, conflicts).
async fn find_conflicts(client: &Client, key: &str, llm: &LlmConfig, max: usize) -> Result<(usize, usize), String> {
    let rows = client
        .query(
            "SELECT s.id, s.content, o.id, o.content, o.visibility, o.user_id \
             FROM (SELECT * FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
                   AND visibility = 'shared' AND embedding IS NOT NULL ORDER BY updated_at DESC LIMIT $2) s \
             CROSS JOIN LATERAL ( \
                 SELECT o.id, o.content, o.visibility, o.user_id FROM llmwiki_memories o \
                 WHERE o.project_key = s.project_key AND o.valid_to IS NULL AND o.status = 'active' AND o.id <> s.id \
                 AND (o.visibility = 'private' OR o.id < s.id) AND o.embedding_model = s.embedding_model AND o.dims = s.dims \
                 AND lower(o.content) <> lower(s.content) \
                 AND 1 - (o.embedding::text::vector <=> s.embedding::text::vector) >= $3 \
                 ORDER BY o.embedding::text::vector <=> s.embedding::text::vector LIMIT 3) o \
             WHERE NOT EXISTS (SELECT 1 FROM llmwiki_memory_conflicts c WHERE c.project_key = $1 AND c.a_id = s.id AND c.b_id = o.id) \
             LIMIT $4",
            &[&key, &RECENT_MEMORIES, &CONFLICT_SIMILARITY, &(max as i64)],
        )
        .await
        .map_err(|err| format!("conflict candidates: {err}"))?;
    if rows.is_empty() {
        return Ok((0, 0));
    }
    let prompt = rows
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. A: {}\n   B: {}", i + 1, r.get::<_, String>(1), r.get::<_, String>(3)))
        .collect::<Vec<_>>()
        .join("\n");
    let reply = crate::agent::provider::LlmClient::new(llm.clone())?.generate_text(CONFLICT_SYSTEM, &prompt, &[]).await?;
    let verdicts = parse_conflicts(&reply, rows.len())?;
    record_verdicts(client, key, "", &rows, &verdicts).await
}

/// Check unchecked pairs of a recent project memory (anyone's, shared or
/// private) and a similar organisation or team memory from `org_key`, with
/// one model call. Returns (checked, conflicts).
async fn find_org_conflicts(client: &Client, key: &str, org_key: &str, llm: &LlmConfig, max: usize) -> Result<(usize, usize), String> {
    let rows = org_conflict_candidates(client, key, org_key, max).await?;
    if rows.is_empty() {
        return Ok((0, 0));
    }
    let prompt = rows
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. A: {}\n   B: {}", i + 1, r.get::<_, String>(1), r.get::<_, String>(3)))
        .collect::<Vec<_>>()
        .join("\n");
    let reply = crate::agent::provider::LlmClient::new(llm.clone())?.generate_text(CONFLICT_SYSTEM, &prompt, &[]).await?;
    let verdicts = parse_conflicts(&reply, rows.len())?;
    record_verdicts(client, key, org_key, &rows, &verdicts).await
}

/// Unchecked (project memory, similar organisation memory) pairs, as rows
/// of a id, a text, b id, b text, a's visibility, a's user.
async fn org_conflict_candidates(client: &Client, key: &str, org_key: &str, max: usize) -> Result<Vec<tokio_postgres::Row>, String> {
    client
        .query(
            "SELECT s.id, s.content, o.id, o.content, s.visibility, s.user_id \
             FROM (SELECT * FROM llmwiki_memories WHERE project_key = $1 AND valid_to IS NULL AND status = 'active' \
                   AND visibility IN ('private', 'shared') AND embedding IS NOT NULL ORDER BY updated_at DESC LIMIT $3) s \
             CROSS JOIN LATERAL ( \
                 SELECT o.id, o.content FROM llmwiki_memories o \
                 WHERE o.project_key = $2 AND o.valid_to IS NULL AND o.status = 'active' AND o.visibility IN ('org', 'team') \
                 AND o.embedding_model = s.embedding_model AND o.dims = s.dims AND lower(o.content) <> lower(s.content) \
                 AND 1 - (o.embedding::text::vector <=> s.embedding::text::vector) >= $4 \
                 ORDER BY o.embedding::text::vector <=> s.embedding::text::vector LIMIT 2) o \
             WHERE NOT EXISTS (SELECT 1 FROM llmwiki_memory_conflicts c WHERE c.project_key = $1 AND c.a_id = s.id AND c.b_id = o.id) \
             LIMIT $5",
            &[&key, &org_key, &RECENT_MEMORIES, &CONFLICT_SIMILARITY, &(max as i64)],
        )
        .await
        .map_err(|err| format!("organisation conflict candidates: {err}"))
}

/// Store each checked pair (`rows`: a id, a text, b id, b text, a's
/// visibility, a's user) with its verdict. Returns (checked, conflicts).
async fn record_verdicts(
    client: &Client,
    key: &str,
    b_key: &str,
    rows: &[tokio_postgres::Row],
    verdicts: &std::collections::BTreeMap<usize, String>,
) -> Result<(usize, usize), String> {
    let mut found = 0;
    for (i, row) in rows.iter().enumerate() {
        let (a, b): (i64, i64) = (row.get(0), row.get(2));
        let viewer: String = if row.get::<_, String>(4) == "shared" { String::new() } else { row.get(5) };
        let reason = verdicts.get(&(i + 1));
        found += usize::from(reason.is_some());
        client
            .execute(
                "INSERT INTO llmwiki_memory_conflicts (project_key, a_id, b_id, viewer, conflict, reason, b_key) VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (project_key, a_id, b_id) DO NOTHING",
                &[&key, &a, &b, &viewer, &reason.is_some(), &reason.cloned().unwrap_or_default(), &b_key],
            )
            .await
            .map_err(|err| format!("conflict record: {err}"))?;
    }
    Ok((rows.len(), found))
}

/// `{"conflicts":[{"pair":1,"reason":"…"}]}` → pair number → reason. Pairs
/// outside 1..=pairs are dropped; a reply without JSON is an error, so the
/// pairs stay unchecked and are tried again next run.
fn parse_conflicts(reply: &str, pairs: usize) -> Result<std::collections::BTreeMap<usize, String>, String> {
    let start = reply.find('{').ok_or("conflict reply has no JSON")?;
    let end = reply.rfind('}').ok_or("conflict reply has no JSON")?;
    let json: Value = serde_json::from_str(&reply[start..=end]).map_err(|err| format!("conflict reply: {err}"))?;
    Ok(json
        .get("conflicts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let pair = c.get("pair").and_then(Value::as_u64)? as usize;
            let reason = c.get("reason").and_then(Value::as_str).unwrap_or("").trim().chars().take(300).collect::<String>();
            (1..=pairs).contains(&pair).then_some((pair, reason))
        })
        .collect())
}

/// A contradiction between two current memories, for whoever may see both.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryConflict {
    pub id: i64,
    pub reason: String,
    pub a: memory::Memory,
    pub b: memory::Memory,
}

/// Open conflicts `viewer` may see: between two shared memories, between a
/// shared memory and one of the viewer's own, and between either and an
/// organisation memory or a memory of one of `teams`. All must be current.
pub async fn list_conflicts(project_path: &str, viewer: &str, teams: &[String], limit: i64) -> Result<Vec<MemoryConflict>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let teams = teams.to_vec();
    let rows = client
        .query(
            "SELECT c.id, c.reason, c.a_id, c.b_id FROM llmwiki_memory_conflicts c \
             JOIN llmwiki_memories a ON a.id = c.a_id AND a.project_key = $1 AND a.valid_to IS NULL AND a.status = 'active' \
             JOIN llmwiki_memories b ON b.id = c.b_id AND b.project_key = CASE WHEN c.b_key = '' THEN $1 ELSE c.b_key END \
                  AND b.valid_to IS NULL AND b.status = 'active' \
             WHERE c.project_key = $1 AND c.conflict AND c.status = 'open' AND (c.viewer = '' OR c.viewer = $2) \
             AND (b.visibility <> 'team' OR b.team = ANY($4)) \
             ORDER BY c.checked_at DESC LIMIT $3",
            &[&key, &viewer.trim(), &limit.clamp(1, 500), &teams],
        )
        .await
        .map_err(|err| format!("conflicts: {err}"))?;
    let mut out = Vec::new();
    for row in &rows {
        let (a, b) = (memory::memory_by_id(&client, row.get(2)).await?, memory::memory_by_id(&client, row.get(3)).await?);
        if let (Some(a), Some(b)) = (a, b) {
            out.push(MemoryConflict { id: row.get(0), reason: row.get(1), a, b });
        }
    }
    Ok(out)
}

/// Mark a conflict resolved or not a conflict, for one `viewer` may see.
pub async fn dismiss_conflict(project_path: &str, id: i64, viewer: &str) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let n = client
        .execute(
            "UPDATE llmwiki_memory_conflicts SET status = 'dismissed' WHERE id = $1 AND project_key = $2 AND (viewer = '' OR viewer = $3)",
            &[&id, &project_key(project_path), &viewer.trim()],
        )
        .await
        .map_err(|err| format!("conflict dismiss: {err}"))?;
    Ok(n > 0)
}

/// Erased memories take their conflict rows (and the reasons quoting them) along.
pub(crate) async fn forget_conflicts(client: &Client, key: &str, ids: &[i64]) -> Result<(), String> {
    if ids.is_empty() {
        return Ok(());
    }
    ensure_schema(client).await?;
    client
        .execute(
            "DELETE FROM llmwiki_memory_conflicts WHERE (project_key = $1 AND (a_id = ANY($2) OR b_id = ANY($2))) OR (b_key = $1 AND b_id = ANY($2))",
            &[&key, &ids],
        )
        .await
        .map_err(|err| format!("conflict erase: {err}"))?;
    Ok(())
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
    fn conflict_replies_are_parsed() {
        let found = parse_conflicts("Sure:\n{\"conflicts\":[{\"pair\":2,\"reason\":\"May against June\"},{\"pair\":9}]}", 3).unwrap();
        assert_eq!(found.into_iter().collect::<Vec<_>>(), vec![(2, "May against June".to_string())]);
        assert!(parse_conflicts("{\"conflicts\":[]}", 3).unwrap().is_empty());
        assert!(parse_conflicts("no idea", 3).is_err());
    }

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
        // Written while the embedding call failed: stored without a vector.
        let bare = add_memory(&project, add("Ravi drives a blue car", "ravi"), None).await.unwrap();
        let opts = ConsolidateOptions { max_profiles: 0, auto_share_users: Some(4), max_conflict_checks: 0 };
        let report = consolidate(&project, None, Some(&embedding), &opts).await.unwrap();
        assert_eq!(report.merged, 1, "{report:?}");
        assert_eq!(report.reembedded, 1, "{report:?}");
        let has_vector: bool = client
            .query_one("SELECT embedding IS NOT NULL FROM llmwiki_memories WHERE id = $1", &[&bare.id])
            .await
            .unwrap()
            .get(0);
        assert!(has_vector);
        assert_eq!(report.share_proposals, 0, "three people is fewer than four");
        assert!(report.linked >= 1, "the inserted copy had no links: {report:?}");
        let current = list_memories(&project, &scope("asha"), 50, false).await.unwrap();
        assert!(current.iter().any(|m| m.id == copy) && current.iter().all(|m| m.id != first.id), "the newer one stays");

        let opts = ConsolidateOptions { max_profiles: 0, auto_share_users: Some(3), max_conflict_checks: 0 };
        let report = consolidate(&project, None, Some(&embedding), &opts).await.unwrap();
        assert_eq!((report.merged, report.share_proposals), (0, 1), "{report:?}");
        let proposals = list_shared(&project, "proposed", 10).await.unwrap();
        assert_eq!(proposals.len(), 1);
        assert!(proposals[0].content.contains("wifi"));
        assert_eq!(consolidate(&project, None, Some(&embedding), &opts).await.unwrap().share_proposals, 0, "proposed once");
        assert!(last_report(&project).await.unwrap().is_some());
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
    }

    /// Run with LLM_WIKI_TEST_PG_URL set: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn org_conflicts_and_core_memory_against_postgres() {
        use crate::commands::memory::{add_memory, delete_memory};
        use crate::commands::memory_org::{self as org, OrgCaller, OrgRead};
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let e = Some(&embedding);
        let project = std::env::temp_dir().join(format!("llm-wiki-orgconflict-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let org_id = format!("test-org-{}", uuid::Uuid::new_v4());
        let org_key = org::store_key(&org_id);
        let admin = OrgCaller::new(&org_id, "boss", true);
        let asha = OrgCaller::new(&org_id, "asha", false);
        let note = |text: &str, visibility: &str, team: &str| NewMemory { content: text.into(), visibility: Some(visibility.into()), team: team.into(), ..Default::default() };

        // The agent Ada learned a limit from Asha; the organisation and the support team set others.
        let ada = MemoryScope { user_id: "asha".into(), agent_id: "ada".into(), ..Default::default() };
        let lesson = add_memory(&project, NewMemory { content: "Support agents may approve refunds up to 500 dollars".into(), scope: ada.clone(), ..Default::default() }, e)
            .await
            .unwrap();
        let rule = org::add(&admin, note("Support agents may approve refunds up to 100 dollars", "org", ""), e).await.unwrap();
        let team_rule = org::add(&admin, note("Support agents may approve refunds up to 50 dollars", "team", "support"), e).await.unwrap();

        // Candidates pair the lesson with both; the verdicts are recorded as a model would give them.
        let client = active_client().await.unwrap();
        let key = project_key(&project);
        let rows = org_conflict_candidates(&client, &key, &org_key, 10).await.unwrap();
        let pairs: Vec<(i64, i64)> = rows.iter().map(|r| (r.get(0), r.get(2))).collect();
        assert!(pairs.contains(&(lesson.id, rule.id)) && pairs.contains(&(lesson.id, team_rule.id)), "{pairs:?}");
        let verdicts = (1..=rows.len()).map(|i| (i, "The limits differ".to_string())).collect();
        record_verdicts(&client, &key, &org_key, &rows, &verdicts).await.unwrap();
        assert!(org_conflict_candidates(&client, &key, &org_key, 10).await.unwrap().is_empty(), "pairs are checked once");

        // Asha sees the org conflict; the team one only once she is in the team; Ravi sees neither (her memory is private).
        let others = |found: Vec<MemoryConflict>| found.into_iter().map(|c| c.b.id).collect::<Vec<_>>();
        assert_eq!(others(list_conflicts(&project, "asha", &[], 10).await.unwrap()), vec![rule.id]);
        let mut both = others(list_conflicts(&project, "asha", &["support".to_string()], 10).await.unwrap());
        both.sort();
        let mut want = vec![rule.id, team_rule.id];
        want.sort();
        assert_eq!(both, want);
        assert!(list_conflicts(&project, "ravi", &["support".to_string()], 10).await.unwrap().is_empty(), "a private memory's conflict leaked");

        // /context: core memory first, and the lesson flagged against the organisation's rule.
        crate::commands::memory_blocks::set(&project, &MemoryScope::default(), "rules", "Escalate refunds you can't approve.", &Default::default(), "boss", true)
            .await
            .unwrap();
        let req = crate::commands::memory_context::ContextRequest {
            query: "How much can support agents approve for refunds".into(),
            scope: ada.clone(),
            include: Some(vec!["blocks".into(), "memories".into()]),
            org: OrgRead::from_scopes(asha.clone(), None),
            ..Default::default()
        };
        let built = crate::commands::memory_context::build(&project, &req, e, "asha").await.unwrap();
        assert!(built.context.starts_with("## Core memory: rules (project)\nEscalate refunds"), "{}", built.context);
        assert!(built.context.contains("up to 500 dollars [contradicts organisation memory: \"Support agents may approve refunds up to 100 dollars\"]"), "{}", built.context);
        assert!(built.conflicts.iter().any(|c| c.memory_id == lesson.id && c.other_id == rule.id));
        assert!(!built.conflicts.iter().any(|c| c.other_id == team_rule.id), "a team's conflict shown to a non-member");

        // Deleting the organisation's rule takes its conflict rows along.
        assert!(delete_memory(&org_key, rule.id).await.unwrap());
        assert!(list_conflicts(&project, "asha", &["support".to_string()], 10).await.unwrap().iter().all(|c| c.b.id != rule.id));

        crate::commands::memory_blocks::delete(&project, &MemoryScope::default(), "rules", true).await.unwrap();
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
        crate::commands::memory::delete_all(&org_key, &MemoryScope::default()).await.unwrap();
    }
}
