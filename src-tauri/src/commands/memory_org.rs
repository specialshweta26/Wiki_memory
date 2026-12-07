//! Organisation and team memory, next to each project's own (`memory`).
//!
//! - **One store per organisation.** Its memories live in `llmwiki_memories`
//!   under the key `org:<org id>`, which every project of the organisation
//!   reads. The desktop, and a server without organisations, use `org:local`.
//! - **Two scopes.** `org` memories are everyone's in the organisation;
//!   `team` memories are their team's members' only (`llmwiki_memory_teams`).
//! - **Reads take the union** of what the caller may see: their own memories
//!   and the project's shared ones (`memory`), plus the organisation's and
//!   their teams' (`search`, merged by `merge`). Agent and run don't narrow
//!   organisation knowledge: it applies to every agent.
//! - **Writes.** Organisation admins write org memory directly; anyone
//!   else's org write is a proposal an admin approves or rejects. Team
//!   members and admins write their team's memory directly; people outside
//!   the team can't. A personal or project memory is promoted with `promote`
//!   (the private original closes once the copy is active).
//! - **One memory per fact.** The same team or org fact from two people is
//!   one memory listing both as supporters; erasing one (`forget_user`)
//!   keeps it for the other.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Client;

use crate::commands::memory::{
    self, close_memory, db, record, row_to_memory, History, Memory, MemoryEvent, MemoryScope, NewMemory, StoreReader, SELECT_COLUMNS,
};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, project_key};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_memory_teams (
    org_id   text        NOT NULL,
    team     text        NOT NULL,
    user_id  text        NOT NULL,
    role     text        NOT NULL DEFAULT 'member',
    added_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, team, user_id)
);
CREATE INDEX IF NOT EXISTS llmwiki_memory_teams_user ON llmwiki_memory_teams (org_id, user_id);
"#;

async fn ensure_schema(client: &Client) -> Result<(), String> {
    memory::ensure_schema(client).await?;
    crate::commands::source_index::ensure_once(client, "memory_org", SCHEMA_SQL).await.map_err(|err| db("memory teams schema", err))
}

/// Who is reading or writing organisation memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgCaller {
    pub org_id: String,
    pub user_id: String,
    /// An organisation admin: writes org memory directly, approves
    /// proposals, manages every team.
    pub admin: bool,
}

impl OrgCaller {
    pub fn new(org_id: &str, user_id: &str, admin: bool) -> Self {
        let org = org_id.trim();
        Self { org_id: if org.is_empty() { "local".into() } else { org.into() }, user_id: user_id.trim().into(), admin }
    }

    /// The store's key, used where `memory` takes a project path.
    pub fn store(&self) -> String {
        store_key(&self.org_id)
    }
}

pub fn store_key(org_id: &str) -> String {
    format!("org:{}", org_id.trim())
}

/// Team names: trimmed, lowercased, at most 64 characters, no control characters.
pub fn normalize_team(name: &str) -> Result<String, String> {
    let team = name.trim().to_lowercase();
    if team.is_empty() {
        return Err("team is required".into());
    }
    if team.chars().count() > 64 || team.chars().any(char::is_control) {
        return Err("team names are at most 64 characters, without control characters".into());
    }
    Ok(team)
}

fn normalize_role(role: Option<&str>) -> Result<&'static str, String> {
    match role.map(str::trim).unwrap_or("member") {
        "" | "member" => Ok("member"),
        "lead" => Ok("lead"),
        other => Err(format!("unknown team role {other:?}; use member or lead")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Team {
    pub team: String,
    /// The caller's role in it (`lead`, `member`), empty when they only see it as admin.
    pub role: String,
    pub members: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TeamMember {
    pub user_id: String,
    pub role: String,
}

/// The caller's teams and their role in each.
async fn roles(client: &Client, caller: &OrgCaller) -> Result<Vec<(String, String)>, String> {
    if caller.user_id.is_empty() {
        return Ok(Vec::new());
    }
    let rows = client
        .query("SELECT team, role FROM llmwiki_memory_teams WHERE org_id = $1 AND user_id = $2 ORDER BY team", &[&caller.org_id, &caller.user_id])
        .await
        .map_err(|err| db("memory teams", err))?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

async fn role_in(client: &Client, caller: &OrgCaller, team: &str) -> Result<Option<String>, String> {
    Ok(roles(client, caller).await?.into_iter().find(|(t, _)| t == team).map(|(_, role)| role))
}

/// The names of the caller's teams.
pub async fn team_names(caller: &OrgCaller) -> Result<Vec<String>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    Ok(roles(&client, caller).await?.into_iter().map(|(t, _)| t).collect())
}

/// The organisation a project belongs to: its workspace's on the hosted
/// server, else `local` (the desktop, or a project outside any workspace).
pub async fn org_for_project(client: &Client, project_path: &str) -> String {
    let key = project_key(project_path);
    let found = client
        .query_opt(
            "SELECT org_id FROM llmwiki_workspaces WHERE project_path = $1 OR project_path = $2 LIMIT 1",
            &[&project_path, &key],
        )
        .await;
    match found {
        Ok(Some(row)) => row.get(0),
        // No row, or no tenancy tables at all (the desktop).
        _ => "local".to_string(),
    }
}

/// Teams the caller belongs to; an admin sees every team of the organisation.
pub async fn teams(caller: &OrgCaller) -> Result<Vec<Team>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let rows = client
        .query(
            "SELECT team, COALESCE(MAX(role) FILTER (WHERE user_id = $2), ''), count(*) FROM llmwiki_memory_teams \
             WHERE org_id = $1 GROUP BY team HAVING $3 OR bool_or(user_id = $2) ORDER BY team",
            &[&caller.org_id, &caller.user_id, &caller.admin],
        )
        .await
        .map_err(|err| db("memory teams", err))?;
    Ok(rows.iter().map(|r| Team { team: r.get(0), role: r.get(1), members: r.get(2) }).collect())
}

/// A team's members, for its members and admins.
pub async fn members(caller: &OrgCaller, team: &str) -> Result<Vec<TeamMember>, String> {
    let team = normalize_team(team)?;
    let client = active_client().await?;
    ensure_schema(&client).await?;
    if !caller.admin && role_in(&client, caller, &team).await?.is_none() {
        return Err(format!("Unknown team: {team}"));
    }
    let rows = client
        .query("SELECT user_id, role FROM llmwiki_memory_teams WHERE org_id = $1 AND team = $2 ORDER BY user_id", &[&caller.org_id, &team])
        .await
        .map_err(|err| db("memory team members", err))?;
    Ok(rows.iter().map(|r| TeamMember { user_id: r.get(0), role: r.get(1) }).collect())
}

/// Add someone to a team or change their role. Admins may do this for any
/// team (creating it with its first member); leads for their own team.
pub async fn set_member(caller: &OrgCaller, team: &str, user_id: &str, role: Option<&str>) -> Result<TeamMember, String> {
    let team = normalize_team(team)?;
    let role = normalize_role(role)?;
    let user = user_id.trim();
    if user.is_empty() {
        return Err("userId is required".into());
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    if !caller.admin && role_in(&client, caller, &team).await?.as_deref() != Some("lead") {
        return Err("Only an organisation admin or the team's lead can change its members".into());
    }
    client
        .execute(
            "INSERT INTO llmwiki_memory_teams (org_id, team, user_id, role) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (org_id, team, user_id) DO UPDATE SET role = EXCLUDED.role",
            &[&caller.org_id, &team, &user, &role],
        )
        .await
        .map_err(|err| db("memory team member", err))?;
    Ok(TeamMember { user_id: user.into(), role: role.into() })
}

/// Take someone off a team: admins, the team's lead, or the person themself.
/// Their team memories stay with the team.
pub async fn remove_member(caller: &OrgCaller, team: &str, user_id: &str) -> Result<bool, String> {
    let team = normalize_team(team)?;
    let user = user_id.trim();
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let allowed = caller.admin || user == caller.user_id || role_in(&client, caller, &team).await?.as_deref() == Some("lead");
    if !allowed {
        return Err("Only an organisation admin, the team's lead or the person themself can do this".into());
    }
    let removed = client
        .execute("DELETE FROM llmwiki_memory_teams WHERE org_id = $1 AND team = $2 AND user_id = $3", &[&caller.org_id, &team, &user])
        .await
        .map_err(|err| db("memory team member remove", err))?;
    Ok(removed > 0)
}

/// Write one team or org memory (no extraction). Returns the event and
/// whether it is active or waiting for an admin.
pub async fn add(caller: &OrgCaller, mut input: NewMemory, embedding: Option<&SearchEmbeddingConfig>) -> Result<MemoryEvent, String> {
    let visibility = memory::normalize_visibility(input.visibility.as_deref());
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let status = match visibility {
        "org" => {
            if caller.admin { "active" } else { "proposed" }
        }
        "team" => {
            let team = normalize_team(&input.team)?;
            if !caller.admin && role_in(&client, caller, &team).await?.is_none() {
                return Err(format!("Not a member of team {team}"));
            }
            input.team = team;
            "active"
        }
        _ => return Err("visibility must be team or org".into()),
    };
    input.visibility = Some(visibility.into());
    input.scope.user_id = caller.user_id.clone();
    // A proposal stays one even when an admin repeats it; an admin's own write is active.
    input.status = (status == "proposed").then(|| "proposed".into());
    memory::add_with_client(&client, &caller.store(), input, embedding).await
}

/// The organisation's and the caller's teams' memories for a query.
/// `org` and `team` choose which of the two to search.
pub async fn search(
    caller: &OrgCaller,
    query: &str,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    history: History,
    org: bool,
    team: bool,
) -> Result<Vec<Memory>, String> {
    if !org && !team {
        return Ok(Vec::new());
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let teams: Vec<String> = if team { roles(&client, caller).await?.into_iter().map(|(t, _)| t).collect() } else { Vec::new() };
    let reader = StoreReader { org, teams: &teams };
    memory::search_store(&client, &caller.store(), query, &reader, limit, embedding, history).await
}

/// What a project read also takes from the organisation's store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgRead {
    pub caller: OrgCaller,
    pub org: bool,
    pub team: bool,
}

impl OrgRead {
    /// From an API's `scopes` list (`user`, `project`, `team`, `org`):
    /// absent means all; `None` when neither team nor org is wanted.
    pub fn from_scopes(caller: OrgCaller, scopes: Option<&[String]>) -> Option<Self> {
        let wants = |name: &str| scopes.is_none_or(|s| s.iter().any(|x| x.trim().eq_ignore_ascii_case(name)));
        let read = Self { caller, org: wants("org"), team: wants("team") };
        (read.org || read.team).then_some(read)
    }
}

/// A project memory search (`memory::search_memories_graph`) plus, with
/// `org`, the organisation's and the caller's teams' memories, merged.
#[allow(clippy::too_many_arguments)]
pub async fn search_with_org(
    project_path: &str,
    query: &str,
    scope: &MemoryScope,
    limit: i64,
    embedding: Option<&SearchEmbeddingConfig>,
    history: History,
    rerank: bool,
    graph: Option<bool>,
    org: Option<&OrgRead>,
) -> Result<Vec<Memory>, String> {
    let project = memory::search_memories_graph(project_path, query, scope, limit, embedding, history, rerank, graph);
    let Some(read) = org else { return project.await };
    let (project, store) = tokio::join!(project, search(&read.caller, query, limit, embedding, history, read.org, read.team));
    let store = store.unwrap_or_else(|err| {
        // Organisation memory is extra context: its failure never fails the project's search.
        eprintln!("[Memory] organisation memory search failed: {err}");
        Vec::new()
    });
    Ok(merge(project?, store, limit.clamp(1, 100) as usize))
}

/// One ranked list from the project's results and the organisation's:
/// ordered by score, as long as the longer of `limit` and the project's list
/// (which may carry graph hops past `limit`).
pub fn merge(project: Vec<Memory>, org: Vec<Memory>, limit: usize) -> Vec<Memory> {
    if org.is_empty() {
        return project;
    }
    let keep = project.len().max(limit);
    let mut all: Vec<Memory> = project.into_iter().chain(org).collect();
    all.sort_by(|a, b| b.score.unwrap_or(0.0).partial_cmp(&a.score.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
    all.truncate(keep);
    all
}

/// Organisation memories the caller may see, newest first.
/// - `status` `active` (default): org memories and their teams' (an admin: every team's).
/// - `status` `proposed`: org proposals, for admins only.
/// - `visibility` (`org` or `team`) and `team` narrow the list.
pub async fn list(caller: &OrgCaller, status: &str, visibility: Option<&str>, team: Option<&str>, limit: i64) -> Result<Vec<Memory>, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let proposed = status == "proposed";
    if proposed && !caller.admin {
        return Err("Only an organisation admin can review proposals".into());
    }
    let mine: Vec<String> = roles(&client, caller).await?.into_iter().map(|(t, _)| t).collect();
    let team = team.map(normalize_team).transpose()?;
    let want = visibility.map(|v| memory::normalize_visibility(Some(v)));
    let rows = client
        .query(
            &format!(
                "SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE project_key = $1 AND status = $2 AND valid_to IS NULL \
                 AND (visibility = 'org' OR (visibility = 'team' AND ($3 OR team = ANY($4)))) \
                 AND ($5::text IS NULL OR visibility = $5) AND ($6::text IS NULL OR team = $6) \
                 ORDER BY updated_at DESC LIMIT $7"
            ),
            &[
                &caller.store(),
                &if proposed { "proposed" } else { "active" },
                &caller.admin,
                &mine,
                &want,
                &team,
                &limit.clamp(1, 1_000),
            ],
        )
        .await
        .map_err(|err| db("organisation memories", err))?;
    Ok(rows.iter().map(row_to_memory).collect())
}

async fn get(client: &Client, caller: &OrgCaller, id: i64) -> Result<Memory, String> {
    let row = client
        .query_opt(&format!("SELECT {SELECT_COLUMNS} FROM llmwiki_memories WHERE id = $1 AND project_key = $2"), &[&id, &caller.store()])
        .await
        .map_err(|err| db("organisation memory", err))?;
    row.as_ref().map(row_to_memory).ok_or_else(|| format!("Unknown memory: {id}"))
}

/// Whether the caller may change or delete this organisation memory: admins
/// any; a team's lead its team's; anyone the memories they wrote that they
/// can still see.
async fn may_change(client: &Client, caller: &OrgCaller, m: &Memory) -> Result<bool, String> {
    if caller.admin {
        return Ok(true);
    }
    let role = if m.visibility == "team" { role_in(client, caller, &m.team).await? } else { None };
    let sees = m.visibility == "org" || role.is_some();
    Ok(role.as_deref() == Some("lead") || (sees && !caller.user_id.is_empty() && m.user_id == caller.user_id))
}

/// Approve an org proposal (admins), optionally with edited text. A
/// promoted memory's private original closes, replaced by it.
pub async fn approve(caller: &OrgCaller, id: i64, content: Option<&str>, embedding: Option<&SearchEmbeddingConfig>) -> Result<Memory, String> {
    if !caller.admin {
        return Err("Only an organisation admin can approve".into());
    }
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let proposal = get(&client, caller, id).await?;
    if proposal.status != "proposed" {
        return Err(format!("No proposal {id}"));
    }
    let approved = memory::approve_memory(&caller.store(), id, content, embedding).await?;
    close_promoted(&client, &proposal, id, &caller.user_id).await?;
    Ok(approved)
}

/// Reject an org proposal (admins): it is deleted, its text erased.
pub async fn reject(caller: &OrgCaller, id: i64) -> Result<bool, String> {
    if !caller.admin {
        return Err("Only an organisation admin can reject".into());
    }
    memory::reject_memory(&caller.store(), id).await
}

/// Delete an organisation memory (see `may_change`).
pub async fn delete(caller: &OrgCaller, id: i64) -> Result<bool, String> {
    let client = active_client().await?;
    ensure_schema(&client).await?;
    let m = get(&client, caller, id).await?;
    if !may_change(&client, caller, &m).await? {
        return Err(format!("Unknown memory: {id}"));
    }
    memory::delete_memory(&caller.store(), id).await
}

/// Make a project memory team or organisation knowledge. The caller must be
/// allowed to see it (the API checks that). The copy is active when the
/// caller may write there directly (`add`); then the original closes,
/// replaced by it. Otherwise it waits for an admin.
pub async fn promote(
    caller: &OrgCaller,
    project_path: &str,
    id: i64,
    visibility: &str,
    team: &str,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<Memory, String> {
    let original = memory::get_memory(project_path, id).await?.ok_or_else(|| format!("Unknown memory: {id}"))?;
    if original.is_replaced() || original.status != "active" {
        return Err(format!("Memory {id} is not current; promote the memory that replaced it"));
    }
    let mut metadata = match original.metadata.clone() {
        Value::Object(map) => map,
        _ => Default::default(),
    };
    metadata.insert("promotedFrom".into(), serde_json::json!({ "project": project_key(project_path), "id": id }));
    let input = NewMemory {
        content: original.content.clone(),
        kind: Some(original.kind.clone()),
        origin: Some(original.origin.clone()),
        scope: MemoryScope { user_id: caller.user_id.clone(), agent_id: original.agent_id.clone(), run_id: String::new() },
        quote: original.quote.clone(),
        session_id: original.session_id.clone(),
        metadata: Some(Value::Object(metadata)),
        expires_at: original.expires_at.clone(),
        observed_at: original.observed_at.clone(),
        valid_from: original.valid_from.clone(),
        entities: original.entities.clone(),
        visibility: Some(visibility.into()),
        team: team.into(),
        ..Default::default()
    };
    let event = add(caller, input, embedding).await?;
    let client = active_client().await?;
    let key = project_key(project_path);
    record(&client, &key, id, "PROMOTE", None, None, &caller.user_id).await?;
    let copy = get(&client, caller, event.id).await?;
    if copy.status == "active" {
        close_promoted(&client, &copy, copy.id, &caller.user_id).await?;
    }
    Ok(copy)
}

/// Close the project memory an organisation memory was promoted from.
async fn close_promoted(client: &Client, copy: &Memory, copy_id: i64, actor: &str) -> Result<(), String> {
    let from = copy.metadata.get("promotedFrom");
    let project = from.and_then(|f| f.get("project")).and_then(Value::as_str);
    let id = from.and_then(|f| f.get("id")).and_then(Value::as_i64);
    if let (Some(project), Some(id)) = (project, id) {
        close_memory(client, project, id, Some(copy_id), actor).await?;
    }
    Ok(())
}

/// Erase a person from the organisation's memory: they leave every team;
/// team and org memories others also support stay (without them), the rest
/// they wrote go, text erased.
pub async fn forget_user(org_id: &str, user_id: &str) -> Result<u64, String> {
    let user = user_id.trim();
    if user.is_empty() {
        return Err("userId is required".into());
    }
    let caller = OrgCaller::new(org_id, user, false);
    let client = active_client().await?;
    ensure_schema(&client).await?;
    client
        .execute("DELETE FROM llmwiki_memory_teams WHERE org_id = $1 AND user_id = $2", &[&caller.org_id, &user])
        .await
        .map_err(|err| db("memory team erase", err))?;
    memory::delete_all(&caller.store(), &MemoryScope { user_id: user.into(), ..Default::default() }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scored(id: i64, score: f64) -> Memory {
        let mut m: Memory = serde_json::from_value(serde_json::json!({
            "id": id, "content": "x", "kind": "fact", "origin": "user_stated", "userId": "", "agentId": "", "runId": "",
            "quote": "", "sessionId": "", "confidence": 0.9, "metadata": {}, "createdAt": "", "updatedAt": ""
        }))
        .unwrap();
        m.score = Some(score);
        m
    }

    #[test]
    fn names_roles_and_merging() {
        assert_eq!(normalize_team("  Platform ").unwrap(), "platform");
        assert!(normalize_team(" ").is_err());
        assert!(normalize_team("a\u{1f}b").is_err());
        assert_eq!(normalize_role(None).unwrap(), "member");
        assert_eq!(normalize_role(Some("lead")).unwrap(), "lead");
        assert!(normalize_role(Some("owner")).is_err());
        assert_eq!(OrgCaller::new(" ", "u", false).store(), "org:local");
        let merged = merge(vec![scored(1, 0.5), scored(2, 0.1)], vec![scored(3, 0.3), scored(4, 0.05)], 3);
        assert_eq!(merged.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 3, 2]);
        assert_eq!(merge(vec![scored(1, 0.5)], vec![], 3).len(), 1);
    }

    /// Run with LLM_WIKI_TEST_PG_URL set: `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn org_and_team_memory_against_postgres() {
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else { return };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let e = Some(&embedding);
        let org = format!("test-org-{}", uuid::Uuid::new_v4());
        let project = std::env::temp_dir().join(format!("llm-wiki-org-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let admin = OrgCaller::new(&org, "boss", true);
        let asha = OrgCaller::new(&org, "asha", false);
        let ravi = OrgCaller::new(&org, "ravi", false);
        let mia = OrgCaller::new(&org, "mia", false);
        let outsider = OrgCaller::new(&format!("{org}-other"), "asha", true);
        let note = |text: &str, visibility: &str, team: &str| NewMemory {
            content: text.into(),
            visibility: Some(visibility.into()),
            team: team.into(),
            ..Default::default()
        };
        let sees = |found: &[Memory], text: &str| found.iter().any(|m| m.content == text);
        const DEPLOY: &str = "The platform team deploys on Tuesdays";
        const EXPENSES: &str = "Expense reports are due on the fifth";
        const OFFICE: &str = "The office closes at 7pm on Fridays";
        const STAGING: &str = "The staging database is pg-stage-2";

        // Teams: the admin creates one; its lead adds a member; others can't.
        set_member(&admin, "Platform", "asha", Some("lead")).await.unwrap();
        set_member(&asha, "platform", "ravi", None).await.unwrap();
        assert!(set_member(&ravi, "platform", "mia", None).await.is_err());
        assert_eq!(teams(&ravi).await.unwrap().iter().map(|t| t.team.as_str()).collect::<Vec<_>>(), vec!["platform"]);
        assert!(teams(&mia).await.unwrap().is_empty());
        assert_eq!(teams(&admin).await.unwrap().len(), 1);
        assert!(members(&mia, "platform").await.is_err());
        assert_eq!(members(&ravi, "platform").await.unwrap().len(), 2);

        // Team memory: members write it, outsiders can't, and only members read it.
        add(&ravi, note(DEPLOY, "team", "platform"), e).await.unwrap();
        assert!(add(&mia, note("Mia guesses the deploy day", "team", "platform"), e).await.is_err());
        let q = "When does the platform team deploy";
        let asha_sees = search(&asha, q, 10, e, History::Auto, true, true).await.unwrap();
        assert!(sees(&asha_sees, DEPLOY));
        assert_eq!(asha_sees.iter().find(|m| m.content == DEPLOY).unwrap().team, "platform");
        assert!(!sees(&search(&mia, q, 10, e, History::Auto, true, true).await.unwrap(), DEPLOY), "team memory leaked outside the team");
        assert!(!sees(&search(&outsider, q, 10, e, History::Auto, true, true).await.unwrap(), DEPLOY), "team memory leaked to another org");
        assert!(!sees(&search(&asha, q, 10, e, History::Auto, true, false).await.unwrap(), DEPLOY), "team memory returned with teams off");

        // Org memory: an admin's is active; a member's waits for approval.
        assert_eq!(add(&admin, note(EXPENSES, "org", ""), e).await.unwrap().event, "ADD");
        let proposed = add(&mia, note(OFFICE, "org", ""), e).await.unwrap();
        assert_eq!(proposed.event, "PROPOSE");
        let q = "When does the office close on Fridays";
        assert!(!sees(&search(&asha, q, 10, e, History::Auto, true, true).await.unwrap(), OFFICE), "a proposal was readable before approval");
        assert!(list(&mia, "proposed", None, None, 10).await.is_err());
        assert_eq!(list(&admin, "proposed", None, None, 10).await.unwrap().len(), 1);
        assert!(reject(&mia, proposed.id).await.is_err());
        approve(&admin, proposed.id, None, e).await.unwrap();
        assert!(sees(&search(&asha, q, 10, e, History::Auto, true, true).await.unwrap(), OFFICE));
        assert!(!sees(&search(&outsider, q, 10, e, History::Auto, true, true).await.unwrap(), OFFICE), "org memory leaked to another org");
        let q = "When are expense reports due";
        assert!(sees(&search(&mia, q, 10, e, History::Auto, true, false).await.unwrap(), EXPENSES));
        assert!(!sees(&search(&mia, q, 10, e, History::Auto, false, true).await.unwrap(), EXPENSES), "org memory returned with org off");
        // Listing: Mia sees org memories but not the platform team's.
        let mia_list = list(&mia, "active", None, None, 50).await.unwrap();
        assert!(sees(&mia_list, EXPENSES) && !sees(&mia_list, DEPLOY));
        assert!(sees(&list(&admin, "active", Some("team"), None, 50).await.unwrap(), DEPLOY));

        // Promotion: Asha's private project memory becomes team knowledge; the original closes.
        let mine = memory::add_memory(
            &project,
            NewMemory { content: STAGING.into(), scope: MemoryScope { user_id: "asha".into(), ..Default::default() }, ..Default::default() },
            e,
        )
        .await
        .unwrap();
        let copy = promote(&asha, &project, mine.id, "team", "platform", e).await.unwrap();
        assert_eq!((copy.visibility.as_str(), copy.status.as_str()), ("team", "active"));
        assert!(memory::get_memory(&project, mine.id).await.unwrap().unwrap().is_replaced());
        assert!(sees(&search(&ravi, "staging database", 10, e, History::Auto, true, true).await.unwrap(), STAGING));
        // A member's promotion to the org waits for an admin; approving closes the original.
        let theirs = memory::add_memory(
            &project,
            NewMemory { content: "Invoices go to finance at ap@example.com".into(), scope: MemoryScope { user_id: "mia".into(), ..Default::default() }, ..Default::default() },
            e,
        )
        .await
        .unwrap();
        let waiting = promote(&mia, &project, theirs.id, "org", "", e).await.unwrap();
        assert_eq!(waiting.status, "proposed");
        assert!(!memory::get_memory(&project, theirs.id).await.unwrap().unwrap().is_replaced());
        approve(&admin, waiting.id, None, e).await.unwrap();
        assert!(memory::get_memory(&project, theirs.id).await.unwrap().unwrap().is_replaced());

        // One memory per fact: Asha states the team fact too; erasing Ravi keeps it for her.
        assert_eq!(add(&asha, note(DEPLOY, "team", "platform"), e).await.unwrap().event, "UPDATE");
        forget_user(&org, "ravi").await.unwrap();
        let kept: Vec<Memory> = list(&asha, "active", Some("team"), Some("platform"), 50).await.unwrap().into_iter().filter(|m| m.content == DEPLOY).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].user_id, "asha");
        assert!(teams(&ravi).await.unwrap().is_empty());

        // Deleting: Mia can't delete team memory she can't see; the lead can.
        assert!(delete(&mia, kept[0].id).await.is_err());
        assert!(delete(&asha, kept[0].id).await.unwrap());

        for user in ["boss", "asha", "mia"] {
            forget_user(&org, user).await.unwrap();
        }
        memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
        memory::delete_all(&store_key(&org), &MemoryScope::default()).await.unwrap();
    }
}
