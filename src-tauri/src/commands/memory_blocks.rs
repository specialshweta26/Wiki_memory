//! Core memory: short, named blocks of text an agent keeps in its prompt
//! and edits itself, next to the searchable memories (`memory`).
//!
//! - **What a block is.** A label (`persona`, `human`, `goals`, `rules`…),
//!   its text, a character limit, and an optional description of what
//!   belongs in it. Blocks are always in the agent's context (`/context`
//!   puts them first), so they hold what must never be missed: who the
//!   agent is, what it knows about the person, the task's plan, standing
//!   rules. Everything else stays in searchable memory.
//! - **Whose block.** Scoped like memories, by project, `user_id` and
//!   `agent_id`. An empty user or agent means "for everyone": a block with
//!   only `agent_id` is that agent's own (its persona); one with only
//!   `user_id` is about that person for every agent; one with neither is the
//!   project's. A reader gets every block that applies to them.
//! - **Editing.** `set` writes the whole text, `append` adds a line, and
//!   `replace` swaps one exact passage (it must occur once), as an agent's
//!   tools do. Over the limit is an error that asks the agent to shorten,
//!   never a silent cut. `expected_version` guards against two writers.
//!   Read-only blocks (rules an admin sets) change only with `force`, which
//!   the API grants to project editors.
//! - **History.** Every change is kept in `llmwiki_memory_block_history`;
//!   erasing a person deletes their blocks and that history.

use serde::{Deserialize, Serialize};
use tokio_postgres::Client;

use crate::commands::memory::{db, MemoryScope};
use crate::commands::source_index::{active_client, project_key};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_memory_blocks (
    id          bigserial   PRIMARY KEY,
    project_key text        NOT NULL,
    user_id     text        NOT NULL DEFAULT '',
    agent_id    text        NOT NULL DEFAULT '',
    label       text        NOT NULL,
    value       text        NOT NULL DEFAULT '',
    description text        NOT NULL DEFAULT '',
    char_limit  integer     NOT NULL DEFAULT 2000,
    read_only   boolean     NOT NULL DEFAULT false,
    version     integer     NOT NULL DEFAULT 1,
    updated_by  text        NOT NULL DEFAULT '',
    created_at  timestamptz NOT NULL DEFAULT now(),
    updated_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (project_key, user_id, agent_id, label)
);
CREATE TABLE IF NOT EXISTS llmwiki_memory_block_history (
    id          bigserial   PRIMARY KEY,
    block_id    bigint      NOT NULL,
    project_key text        NOT NULL,
    old_value   text,
    new_value   text,
    actor       text        NOT NULL DEFAULT '',
    at          timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS llmwiki_memory_block_history_block ON llmwiki_memory_block_history (block_id, at);
"#;

/// Default and largest character limits of one block.
pub const DEFAULT_LIMIT: i32 = 2_000;
pub const MAX_LIMIT: i32 = 20_000;
/// Blocks per reader, so the always-present part of a prompt stays small.
const MAX_BLOCKS: i64 = 20;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    crate::commands::source_index::ensure_once(client, "memory_blocks", SCHEMA_SQL).await.map_err(|err| db("memory blocks schema", err))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryBlock {
    pub id: i64,
    pub label: String,
    pub value: String,
    pub description: String,
    pub user_id: String,
    pub agent_id: String,
    pub limit: i32,
    pub read_only: bool,
    pub version: i32,
    pub updated_by: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BlockChange {
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub actor: String,
    pub at: String,
}

/// Options for `set`: the description and limit (kept when absent),
/// read-only, and the version the writer last read.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockOptions {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub limit: Option<i32>,
    #[serde(default)]
    pub read_only: Option<bool>,
    #[serde(default)]
    pub expected_version: Option<i32>,
}

const COLUMNS: &str = "id, label, value, description, user_id, agent_id, char_limit, read_only, version, updated_by, \
     to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

fn row_to_block(row: &tokio_postgres::Row) -> MemoryBlock {
    MemoryBlock {
        id: row.get(0),
        label: row.get(1),
        value: row.get(2),
        description: row.get(3),
        user_id: row.get(4),
        agent_id: row.get(5),
        limit: row.get(6),
        read_only: row.get(7),
        version: row.get(8),
        updated_by: row.get(9),
        updated_at: row.get(10),
    }
}

/// Labels: lowercase letters, digits, `_` and `-`, 1–64 characters.
pub fn normalize_label(label: &str) -> Result<String, String> {
    let label = label.trim().to_lowercase();
    let ok = !label.is_empty() && label.len() <= 64 && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if ok { Ok(label) } else { Err("block labels are 1–64 characters: letters, digits, _ and -".into()) }
}

fn check_limit(label: &str, value: &str, limit: i32) -> Result<(), String> {
    let n = value.chars().count();
    if n as i64 > limit as i64 {
        return Err(format!("block {label} would be {n} characters, over its {limit}-character limit; shorten or summarise it first"));
    }
    Ok(())
}

/// Every block that applies to `scope`, project-wide ones first, then by label.
pub async fn list(project_path: &str, scope: &MemoryScope) -> Result<Vec<MemoryBlock>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(
            &format!(
                "SELECT {COLUMNS} FROM llmwiki_memory_blocks WHERE project_key = $1 \
                 AND (user_id = '' OR user_id = $2) AND (agent_id = '' OR agent_id = $3) \
                 ORDER BY (user_id <> '') , (agent_id <> ''), label LIMIT $4"
            ),
            &[&project_key(project_path), &scope.user_id.trim(), &scope.agent_id.trim(), &MAX_BLOCKS],
        )
        .await
        .map_err(|err| db("memory blocks", err))?;
    Ok(rows.iter().map(row_to_block).collect())
}

async fn find(client: &Client, key: &str, scope: &MemoryScope, label: &str) -> Result<Option<MemoryBlock>, String> {
    let row = client
        .query_opt(
            &format!("SELECT {COLUMNS} FROM llmwiki_memory_blocks WHERE project_key = $1 AND user_id = $2 AND agent_id = $3 AND label = $4"),
            &[&key, &scope.user_id.trim(), &scope.agent_id.trim(), &label],
        )
        .await
        .map_err(|err| db("memory block", err))?;
    Ok(row.as_ref().map(row_to_block))
}

/// The block with exactly this scope and label.
pub async fn get(project_path: &str, scope: &MemoryScope, label: &str) -> Result<Option<MemoryBlock>, String> {
    let label = normalize_label(label)?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    find(&client, &project_key(project_path), scope, &label).await
}

/// Write a block's whole text (creating it). `force` lets an editor change
/// a read-only block or make one read-only.
pub async fn set(
    project_path: &str,
    scope: &MemoryScope,
    label: &str,
    value: &str,
    opts: &BlockOptions,
    actor: &str,
    force: bool,
) -> Result<MemoryBlock, String> {
    let label = normalize_label(label)?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let existing = find(&client, &key, scope, &label).await?;
    // Guardrails: a block is in the agent's prompt on every turn, so new lines
    // that instruct the AI or claim a rule change are refused (a project
    // editor, `force`, may still write them); secrets are always redacted.
    let (redacted, _) = crate::commands::guard::redact_secrets(&crate::commands::guard::strip_hidden(value));
    let value = redacted.as_str();
    if !force && crate::commands::guard::enabled() {
        let before: std::collections::HashSet<&str> = existing.as_ref().map(|b| b.value.lines().map(str::trim).collect()).unwrap_or_default();
        let added: Vec<&str> = value.lines().map(str::trim).filter(|l| !l.is_empty() && !before.contains(l)).collect();
        let flags = crate::commands::guard::injection_flags(&added.join("\n"));
        if !flags.is_empty() {
            return Err(format!("Refused: core memory can't hold instructions to the AI or rule changes ({}); a project editor can set this block", flags.join("; ")));
        }
    }
    if let Some(block) = &existing {
        if block.read_only && !force {
            return Err(format!("Only a project editor can change the read-only block {label}"));
        }
        if let Some(expected) = opts.expected_version.filter(|v| *v != block.version) {
            return Err(format!("Conflict: block {label} is at version {}, not {expected}; read it again", block.version));
        }
    } else if opts.expected_version.is_some_and(|v| v != 0) {
        return Err(format!("Conflict: block {label} does not exist yet"));
    }
    if opts.read_only == Some(true) && !force {
        return Err("Only a project editor can make a block read-only".into());
    }
    let limit = opts.limit.or(existing.as_ref().map(|b| b.limit)).unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let value = value.trim();
    check_limit(&label, value, limit)?;
    let description = opts.description.clone().or(existing.as_ref().map(|b| b.description.clone())).unwrap_or_default();
    let read_only = opts.read_only.or(existing.as_ref().map(|b| b.read_only)).unwrap_or(false);
    let row = client
        .query_one(
            &format!(
                "INSERT INTO llmwiki_memory_blocks (project_key, user_id, agent_id, label, value, description, char_limit, read_only, updated_by) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (project_key, user_id, agent_id, label) DO UPDATE SET value = EXCLUDED.value, description = EXCLUDED.description, \
                 char_limit = EXCLUDED.char_limit, read_only = EXCLUDED.read_only, updated_by = EXCLUDED.updated_by, \
                 version = llmwiki_memory_blocks.version + 1, updated_at = now() RETURNING {COLUMNS}"
            ),
            &[&key, &scope.user_id.trim(), &scope.agent_id.trim(), &label, &value, &description, &limit, &read_only, &actor],
        )
        .await
        .map_err(|err| db("memory block write", err))?;
    let block = row_to_block(&row);
    let old = existing.as_ref().map(|b| b.value.as_str());
    if old != Some(value) {
        client
            .execute(
                "INSERT INTO llmwiki_memory_block_history (block_id, project_key, old_value, new_value, actor) VALUES ($1, $2, $3, $4, $5)",
                &[&block.id, &key, &old, &value, &actor],
            )
            .await
            .map_err(|err| db("memory block history", err))?;
    }
    Ok(block)
}

/// Add a line to the end of a block (creating it).
pub async fn append(project_path: &str, scope: &MemoryScope, label: &str, text: &str, actor: &str, force: bool) -> Result<MemoryBlock, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("text is required".into());
    }
    let current = get(project_path, scope, label).await?;
    let value = match &current {
        Some(block) if !block.value.trim().is_empty() => format!("{}\n{text}", block.value.trim_end()),
        _ => text.to_string(),
    };
    let opts = BlockOptions { expected_version: Some(current.as_ref().map_or(0, |b| b.version)), ..Default::default() };
    set(project_path, scope, label, &value, &opts, actor, force).await
}

/// Swap one exact passage of a block for another (empty `new` deletes it).
/// The passage must occur exactly once, so the agent can't edit the wrong one.
pub async fn replace(project_path: &str, scope: &MemoryScope, label: &str, old: &str, new: &str, actor: &str, force: bool) -> Result<MemoryBlock, String> {
    if old.is_empty() {
        return Err("old is required".into());
    }
    let label_norm = normalize_label(label)?;
    let block = get(project_path, scope, &label_norm).await?.ok_or_else(|| format!("Unknown block: {label_norm}"))?;
    match block.value.matches(old).count() {
        0 => return Err(format!("Block {label_norm} does not contain that text; read it again and copy the passage exactly")),
        1 => {}
        n => return Err(format!("That text occurs {n} times in block {label_norm}; include more of it so it is unique")),
    }
    let value = block.value.replacen(old, new, 1);
    let value = value.lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
    let opts = BlockOptions { expected_version: Some(block.version), ..Default::default() };
    set(project_path, scope, &label_norm, &value, &opts, actor, force).await
}

/// Delete a block and its history.
pub async fn delete(project_path: &str, scope: &MemoryScope, label: &str, force: bool) -> Result<bool, String> {
    let label = normalize_label(label)?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let Some(block) = find(&client, &key, scope, &label).await? else { return Ok(false) };
    if block.read_only && !force {
        return Err(format!("Only a project editor can delete the read-only block {label}"));
    }
    client.execute("DELETE FROM llmwiki_memory_blocks WHERE id = $1", &[&block.id]).await.map_err(|err| db("memory block delete", err))?;
    client
        .execute("DELETE FROM llmwiki_memory_block_history WHERE block_id = $1", &[&block.id])
        .await
        .map_err(|err| db("memory block history erase", err))?;
    Ok(true)
}

/// A block's changes, newest first.
pub async fn history(project_path: &str, scope: &MemoryScope, label: &str) -> Result<Vec<BlockChange>, String> {
    let label = normalize_label(label)?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let key = project_key(project_path);
    let Some(block) = find(&client, &key, scope, &label).await? else { return Err(format!("Unknown block: {label}")) };
    let rows = client
        .query(
            "SELECT old_value, new_value, actor, to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
             FROM llmwiki_memory_block_history WHERE block_id = $1 ORDER BY at DESC, id DESC LIMIT 100",
            &[&block.id],
        )
        .await
        .map_err(|err| db("memory block history", err))?;
    Ok(rows.iter().map(|r| BlockChange { old_value: r.get(0), new_value: r.get(1), actor: r.get(2), at: r.get(3) }).collect())
}

/// Erasing a person (or one of their agents or runs): their blocks and
/// those blocks' history go; their name leaves the history of blocks that stay.
pub(crate) async fn forget(client: &Client, key: &str, scope: &MemoryScope) -> Result<u64, String> {
    let user = scope.user_id.trim();
    let agent = scope.agent_id.trim();
    if user.is_empty() && agent.is_empty() {
        return Ok(0);
    }
    ensure_schema(client).await?;
    let ids: Vec<i64> = client
        .query(
            "DELETE FROM llmwiki_memory_blocks WHERE project_key = $1 AND ($2 = '' OR user_id = $2) AND ($3 = '' OR agent_id = $3) RETURNING id",
            &[&key, &user, &agent],
        )
        .await
        .map_err(|err| db("memory blocks erase", err))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    if !ids.is_empty() {
        client
            .execute("DELETE FROM llmwiki_memory_block_history WHERE block_id = ANY($1)", &[&ids])
            .await
            .map_err(|err| db("memory block history erase", err))?;
    }
    if !user.is_empty() && agent.is_empty() {
        client
            .execute("UPDATE llmwiki_memory_block_history SET actor = '' WHERE project_key = $1 AND actor = $2", &[&key, &user])
            .await
            .map_err(|err| db("memory block history actor erase", err))?;
    }
    Ok(ids.len() as u64)
}

/// The blocks as prompt text: one section per block, in `list` order.
pub fn render(blocks: &[MemoryBlock]) -> String {
    blocks
        .iter()
        .filter(|b| !b.value.trim().is_empty())
        .map(|b| {
            let whose = match (b.user_id.is_empty(), b.agent_id.is_empty()) {
                (true, true) => "project",
                (true, false) => "agent",
                (false, true) => "person",
                (false, false) => "person, this agent",
            };
            let lock = if b.read_only { ", read-only" } else { "" };
            format!("## Core memory: {} ({whose}{lock})\n{}\n", b.label, b.value.trim())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_limits_and_rendering() {
        assert_eq!(normalize_label(" Persona ").unwrap(), "persona");
        assert!(normalize_label("two words").is_err());
        assert!(normalize_label("").is_err());
        assert!(check_limit("human", "abcd", 3).unwrap_err().contains("over its 3-character limit"));
        assert!(check_limit("human", "abc", 3).is_ok());
        let block = |label: &str, user: &str, agent: &str, value: &str| MemoryBlock {
            id: 1,
            label: label.into(),
            value: value.into(),
            description: String::new(),
            user_id: user.into(),
            agent_id: agent.into(),
            limit: 100,
            read_only: label == "rules",
            version: 1,
            updated_by: String::new(),
            updated_at: String::new(),
        };
        let text = render(&[block("rules", "", "", "Never share prices."), block("persona", "", "bot", "I am Ada."), block("empty", "u", "", " ")]);
        assert!(text.starts_with("## Core memory: rules (project, read-only)\nNever share prices.\n"));
        assert!(text.contains("## Core memory: persona (agent)\nI am Ada."));
        assert!(!text.contains("empty"));
    }

    /// Run with LLM_WIKI_TEST_PG_URL set: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn blocks_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let project = std::env::temp_dir().join(format!("llm-wiki-blocks-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let scope = |user: &str, agent: &str| MemoryScope { user_id: user.into(), agent_id: agent.into(), ..Default::default() };
        let none = BlockOptions::default();

        // The agent's persona, a block about Asha for that agent, a project rule.
        set(&project, &scope("", "ada"), "persona", "I am Ada, a support agent.", &none, "ada", false).await.unwrap();
        let human = set(&project, &scope("asha", "ada"), "human", "Asha prefers email.", &BlockOptions { limit: Some(60), ..none.clone() }, "ada", false)
            .await
            .unwrap();
        assert_eq!(human.version, 1);
        assert!(set(&project, &scope("", ""), "rules", "Never share prices.", &BlockOptions { read_only: Some(true), ..none.clone() }, "ada", false)
            .await
            .is_err());
        set(&project, &scope("", ""), "rules", "Never share prices.", &BlockOptions { read_only: Some(true), ..none.clone() }, "boss", true).await.unwrap();

        // Readers get the blocks that apply to them, project-wide first.
        let labels = |blocks: Vec<MemoryBlock>| blocks.into_iter().map(|b| b.label).collect::<Vec<_>>();
        assert_eq!(labels(list(&project, &scope("asha", "ada")).await.unwrap()), vec!["rules", "persona", "human"]);
        assert_eq!(labels(list(&project, &scope("ravi", "ada")).await.unwrap()), vec!["rules", "persona"], "Asha's block leaked to Ravi");
        assert_eq!(labels(list(&project, &scope("asha", "other")).await.unwrap()), vec!["rules"]);

        // Editing as an agent would: append, replace, limits, versions, read-only.
        let appended = append(&project, &scope("asha", "ada"), "human", "Asha is in Pune.", "ada", false).await.unwrap();
        assert_eq!(appended.value, "Asha prefers email.\nAsha is in Pune.");
        assert_eq!(appended.version, 2);
        let replaced = replace(&project, &scope("asha", "ada"), "human", "in Pune", "in Mumbai", "ada", false).await.unwrap();
        assert_eq!(replaced.value, "Asha prefers email.\nAsha is in Mumbai.");
        assert!(replace(&project, &scope("asha", "ada"), "human", "in Delhi", "x", "ada", false).await.unwrap_err().contains("does not contain"));
        assert!(append(&project, &scope("asha", "ada"), "human", &"x".repeat(40), "ada", false).await.unwrap_err().contains("limit"));
        let stale = BlockOptions { expected_version: Some(1), ..none.clone() };
        assert!(set(&project, &scope("asha", "ada"), "human", "x", &stale, "ada", false).await.unwrap_err().starts_with("Conflict"));
        assert!(append(&project, &scope("", ""), "rules", "Be rude.", "ada", false).await.is_err());
        assert!(delete(&project, &scope("", ""), "rules", false).await.is_err());
        assert_eq!(history(&project, &scope("asha", "ada"), "human").await.unwrap().len(), 3);

        // Erasing Asha takes her blocks and their history; the rest stay.
        let client = active_client().await.unwrap();
        assert_eq!(forget(&client, &project_key(&project), &scope("asha", "")).await.unwrap(), 1);
        assert!(get(&project, &scope("asha", "ada"), "human").await.unwrap().is_none());
        assert_eq!(labels(list(&project, &scope("asha", "ada")).await.unwrap()), vec!["rules", "persona"]);

        assert!(delete(&project, &scope("", ""), "rules", true).await.unwrap());
        assert!(delete(&project, &scope("", "ada"), "persona", false).await.unwrap());
    }
}
