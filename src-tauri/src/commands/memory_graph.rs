//! Memories linked to the knowledge graph (plans/memory-graph-research.md, step 1).
//!
//! - Each memory is linked to the graph entities it is about
//!   (`llmwiki_kg_memory_links`). The graph's own entities are reused: a memory
//!   about "Acme" joins what documents, records and other chats say about Acme.
//! - A name the graph doesn't know yet becomes an entity of its own, private
//!   to the memory's owner (`acl`), so a chat-only project still gets a graph.
//!   When several people name it, its `acl` lists them all; memories and facts
//!   keep their own scope, so nobody sees another person's memories.
//! - Memory search follows the links (`hop_entities`). It starts from the
//!   entities the question names and the entities of its best hits. The first
//!   hop goes through the memories that share them and through current graph
//!   facts; a second hop goes on from the best memories the first reached.
//!   This reaches memories a plain search misses: "where does the person
//!   Caroline met at the support group work?"
//! - A hop to a memory search already found adds to its score, so the next
//!   link of a chain moves up. Memories only a hop found come after the direct
//!   hits (up to a quarter of the limit more), never instead of them.

use std::collections::HashMap;

use tokio_postgres::Client;

use crate::commands::knowledge_graph::{canonical_key, ensure_schema as ensure_graph};

/// Entities followed from one search, at most.
const HOP_ENTITIES: i64 = 40;
/// Best hits whose entities are followed.
pub(crate) const HOP_FROM_TOP: usize = 5;
/// A memory reached by a hop scores this share of the hit it came from.
pub(crate) const HOP_DECAY: f64 = 0.8;
/// Memories added through hops, at most per entity and per search.
pub(crate) const HOPS_PER_ENTITY: usize = 3;
pub(crate) const HOPS_PER_SEARCH: usize = 6;

fn db(context: &str, err: tokio_postgres::Error) -> String {
    let detail = err.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| err.to_string());
    format!("{context} failed: {detail}")
}

/// A display name for a lowercased entity key: "caroline smith" → "Caroline Smith".
pub(crate) fn display_name(key: &str) -> String {
    key.split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether plain memory search follows graph links by default
/// (`LLM_WIKI_MEMORY_GRAPH=on`). Off: on LoCoMo, hops made no measurable
/// difference (0.815–0.833 overall across runs with and without them, within
/// run-to-run noise), and off keeps search's `limit` exact. `/context` asks
/// for hops itself; any search can with `graph: true`.
pub(crate) fn hops_enabled() -> bool {
    matches!(std::env::var("LLM_WIKI_MEMORY_GRAPH").ok().as_deref().map(str::trim), Some("on" | "1" | "true"))
}

fn owner_acl(owner: &str) -> Vec<String> {
    let owner = owner.trim();
    if owner.is_empty() { Vec::new() } else { vec![owner.to_string()] }
}

/// Link a memory to the entities named by `names` (lowercased), creating
/// entities the graph doesn't have yet. Returns how many links exist now.
pub(crate) async fn link(client: &Client, key: &str, memory_id: i64, names: &[String], owner: &str) -> Result<usize, String> {
    if names.is_empty() {
        return Ok(0);
    }
    ensure_graph(client).await?;
    let acl = owner_acl(owner);
    let viewer = owner.trim().to_string();
    let mut linked = 0;
    for name in names {
        let canonical = canonical_key(name);
        if canonical.is_empty() {
            continue;
        }
        // Shared entities first, then the owner's own.
        let known: Option<i64> = client
            .query_opt(
                "SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 AND (canonical_key = $2 OR $2 = ANY(alias_keys)) \
                 AND (cardinality(acl) = 0 OR $3 = ANY(acl)) ORDER BY cardinality(acl), mention_count DESC, id LIMIT 1",
                &[&key, &canonical, &viewer],
            )
            .await
            .map_err(|err| db("memory entity lookup", err))?
            .map(|row| row.get(0));
        let id = match known {
            Some(id) => Some(id),
            None => client
                .query_opt(
                    // Someone else's private entity of that name: it becomes
                    // visible to this owner too (the graph's own rule for
                    // entities learned from several people's chats). Each
                    // person still sees only their own memories and facts.
                    "INSERT INTO llmwiki_kg_entities (project_key, canonical_key, name, entity_type, search_text, mention_count, acl) \
                     VALUES ($1, $2, $3, 'other', $3, 1, $4) ON CONFLICT (project_key, canonical_key) DO UPDATE SET \
                     acl = CASE WHEN cardinality(llmwiki_kg_entities.acl) = 0 OR cardinality(EXCLUDED.acl) = 0 THEN '{}'::text[] \
                     ELSE ARRAY(SELECT DISTINCT unnest(llmwiki_kg_entities.acl || EXCLUDED.acl)) END RETURNING id",
                    &[&key, &canonical, &display_name(name), &acl],
                )
                .await
                .map_err(|err| db("memory entity insert", err))?
                .map(|row| row.get(0)),
        };
        let Some(id) = id else { continue };
        client
            .execute("INSERT INTO llmwiki_kg_memory_links (memory_id, entity_id) VALUES ($1, $2) ON CONFLICT DO NOTHING", &[&memory_id, &id])
            .await
            .map_err(|err| db("memory link", err))?;
        linked += 1;
    }
    Ok(linked)
}

/// Remove the links of deleted memories.
pub(crate) async fn unlink(client: &Client, memory_ids: &[i64]) -> Result<(), String> {
    if memory_ids.is_empty() {
        return Ok(());
    }
    ensure_graph(client).await?;
    client
        .execute("DELETE FROM llmwiki_kg_memory_links WHERE memory_id = ANY($1)", &[&memory_ids])
        .await
        .map_err(|err| db("memory unlink", err))?;
    Ok(())
}

/// Erasing `owner`: graph entities and facts only they could see go; those
/// they shared with others stay, without them in the `acl`. Entities and facts
/// everyone sees (an empty `acl`) are untouched.
pub(crate) async fn forget_owner(client: &Client, key: &str, owner: &str) -> Result<(), String> {
    let owner = owner.trim();
    if owner.is_empty() {
        return Ok(());
    }
    ensure_graph(client).await?;
    let only = vec![owner.to_string()];
    for table in ["llmwiki_kg_facts", "llmwiki_kg_entities"] {
        client
            .execute(format!("DELETE FROM {table} WHERE project_key = $1 AND acl = $2::text[]").as_str(), &[&key, &only])
            .await
            .map_err(|err| db("graph owner erase", err))?;
        client
            .execute(
                format!("UPDATE {table} SET acl = array_remove(acl, $2) WHERE project_key = $1 AND $2 = ANY(acl)").as_str(),
                &[&key, &owner],
            )
            .await
            .map_err(|err| db("graph owner acl", err))?;
    }
    Ok(())
}

/// Entities to follow for a search, each with the score a memory reached
/// through it starts from, and the memory it came from (0 for a fact):
/// - entities of the best hits (`top`, id and score) that the question
///   doesn't name: the hit's score (a hop from that hit);
/// - neighbours in current graph facts of the entities the question names
///   (`names`, lowercased): `facts_weight`.
/// The question's own entities are left out: memories about them are the
/// entity search's. Only entities `viewer` may see.
pub(crate) async fn hop_entities(
    client: &Client,
    key: &str,
    names: &[String],
    top: &[(i64, f64)],
    facts_weight: f64,
    viewer: &str,
) -> Result<HashMap<i64, (f64, i64)>, String> {
    ensure_graph(client).await?;
    let keys: Vec<String> = names.iter().map(|n| canonical_key(n)).filter(|k| !k.is_empty()).collect();
    let viewer = viewer.trim().to_string();
    let seeds: Vec<i64> = if keys.is_empty() {
        Vec::new()
    } else {
        client
            .query(
                "SELECT id FROM llmwiki_kg_entities WHERE project_key = $1 AND (canonical_key = ANY($2) OR alias_keys && $2) \
                 AND (cardinality(acl) = 0 OR $3 = ANY(acl))",
                &[&key, &keys, &viewer],
            )
            .await
            .map_err(|err| db("memory hop seeds", err))?
            .iter()
            .map(|row| row.get(0))
            .collect()
    };
    let mut out: HashMap<i64, (f64, i64)> = HashMap::new();
    let top_ids: Vec<i64> = top.iter().map(|(id, _)| *id).collect();
    if !top_ids.is_empty() {
        let rows = client
            .query(
                "SELECT memory_id, entity_id FROM llmwiki_kg_memory_links WHERE memory_id = ANY($1) AND entity_id <> ALL($2)",
                &[&top_ids, &seeds],
            )
            .await
            .map_err(|err| db("memory hop links", err))?;
        for row in &rows {
            let (memory, entity): (i64, i64) = (row.get(0), row.get(1));
            let score = top.iter().find(|(id, _)| *id == memory).map(|(_, s)| *s).unwrap_or(0.0);
            let slot = out.entry(entity).or_insert((0.0, memory));
            if score > slot.0 {
                *slot = (score, memory);
            }
        }
    }
    if !seeds.is_empty() && facts_weight > 0.0 {
        let rows = client
            .query(
                "SELECT CASE WHEN f.subject_id = ANY($2) THEN f.object_id ELSE f.subject_id END AS id, count(*) AS n \
                 FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND f.invalid_at IS NULL AND f.object_id IS NOT NULL \
                 AND (f.subject_id = ANY($2) OR f.object_id = ANY($2)) AND (cardinality(f.acl) = 0 OR $3 = ANY(f.acl)) \
                 GROUP BY 1 ORDER BY n DESC LIMIT $4",
                &[&key, &seeds, &viewer, &HOP_ENTITIES],
            )
            .await
            .map_err(|err| db("memory hop facts", err))?;
        for row in &rows {
            let entity: i64 = row.get(0);
            if !seeds.contains(&entity) {
                out.entry(entity).or_insert((facts_weight, 0));
            }
        }
    }
    if out.len() > HOP_ENTITIES as usize {
        let mut ranked: Vec<(i64, (f64, i64))> = out.into_iter().collect();
        ranked.sort_by(|a, b| b.1 .0.partial_cmp(&a.1 .0).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(HOP_ENTITIES as usize);
        out = ranked.into_iter().collect();
    }
    Ok(out)
}

/// Link memories written before links existed (or whose linking failed),
/// at most `limit` of them. Returns how many got at least one link.
pub async fn link_existing(project_path: &str, limit: i64) -> Result<usize, String> {
    let client = crate::commands::source_index::active_client().await?;
    ensure_graph(&client).await?;
    let key = crate::commands::source_index::project_key(project_path);
    let mut after: i64 = 0;
    let mut seen: i64 = 0;
    let mut done = 0;
    while seen < limit {
        let rows = client
            .query(
                "SELECT m.id, m.user_id, m.entities FROM llmwiki_memories m WHERE m.project_key = $1 AND m.id > $2 \
                 AND cardinality(m.entities) > 0 \
                 AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_memory_links l WHERE l.memory_id = m.id) ORDER BY m.id LIMIT 500",
                &[&key, &after],
            )
            .await
            .map_err(|err| db("unlinked memories", err))?;
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            after = row.get(0);
            seen += 1;
            let names: Vec<String> = row.get(2);
            let owner: String = row.get(1);
            if link(&client, &key, after, &names, &owner).await? > 0 {
                done += 1;
            }
        }
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_are_title_case() {
        assert_eq!(display_name("caroline smith"), "Caroline Smith");
        assert_eq!(display_name("acme"), "Acme");
        assert_eq!(display_name(""), "");
    }

    /// A memory one hop away (Caroline → Jordan → Jordan's job) is found only
    /// with graph hops; another person's memories never are.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn graph_hops_reach_linked_memories_against_postgres() {
        use crate::commands::memory::{add_memory, search_memories_graph, History, MemoryScope, NewMemory};
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let project = std::env::temp_dir().join(format!("llm-wiki-memory-graph-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let asha = MemoryScope { user_id: "asha".into(), ..Default::default() };
        let ravi = MemoryScope { user_id: "ravi".into(), ..Default::default() };
        let add = |content: &str, scope: &MemoryScope| NewMemory { content: content.into(), scope: scope.clone(), ..Default::default() };

        add_memory(&project, add("Caroline met Jordan at the support group in May", &asha), Some(&embedding)).await.unwrap();
        let job = add_memory(&project, add("Jordan is a nurse at City Hospital", &asha), Some(&embedding)).await.unwrap();
        for filler in ["Caroline likes painting sunsets", "Caroline adopted a dog named Oscar", "Melanie runs every morning", "Caroline is moving to Denver"] {
            add_memory(&project, add(filler, &asha), Some(&embedding)).await.unwrap();
        }
        let other = add_memory(&project, add("Jordan owes Ravi money", &ravi), Some(&embedding)).await.unwrap();

        let question = "What does the person Caroline met at the support group do for a living?";
        let search = |graph: bool| {
            let (project, asha, embedding) = (project.clone(), asha.clone(), embedding.clone());
            async move { search_memories_graph(&project, question, &asha, 3, Some(&embedding), History::Current, false, Some(graph)).await.unwrap() }
        };
        let plain = search(false).await;
        assert!(plain.iter().all(|m| m.id != job.id), "plain search misses the hop: {:?}", plain.iter().map(|m| &m.content).collect::<Vec<_>>());
        let hops = search(true).await;
        assert!(hops.iter().any(|m| m.id == job.id), "graph hops find it: {:?}", hops.iter().map(|m| &m.content).collect::<Vec<_>>());
        assert!(hops.iter().all(|m| m.id != other.id && m.user_id == "asha"), "never another person's memory");

        // Both people named Jordan: one entity, visible to both.
        let client = crate::commands::source_index::active_client().await.unwrap();
        let key = crate::commands::source_index::project_key(&project);
        let row = client
            .query_one("SELECT acl FROM llmwiki_kg_entities WHERE project_key = $1 AND canonical_key = 'jordan'", &[&key])
            .await
            .unwrap();
        let mut acl: Vec<String> = row.get(0);
        acl.sort();
        assert_eq!(acl, vec!["asha".to_string(), "ravi".to_string()]);

        // Deleting a memory removes its links; the backfill relinks nothing twice.
        crate::commands::memory::delete_memory(&project, other.id).await.unwrap();
        let links: i64 = client.query_one("SELECT count(*) FROM llmwiki_kg_memory_links WHERE memory_id = $1", &[&other.id]).await.unwrap().get(0);
        assert_eq!(links, 0);
        assert_eq!(link_existing(&project, 100).await.unwrap(), 0);
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
    }

    /// Vivek → Sana → Volans → Volans's customer: the second hop reaches it.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn second_hop_follows_a_chain_against_postgres() {
        use crate::commands::memory::{add_memory, search_memories_graph, History, MemoryScope, NewMemory};
        use crate::commands::source_index::{set_active_config, tests::fake_embedding_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let embedding = fake_embedding_config();
        let project = std::env::temp_dir().join(format!("llm-wiki-memory-chain-{}", uuid::Uuid::new_v4())).to_string_lossy().to_string();
        let asha = MemoryScope { user_id: "asha".into(), ..Default::default() };
        let add = |content: &str| NewMemory { content: content.into(), scope: asha.clone(), ..Default::default() };

        add_memory(&project, add("Vivek reports to Sana"), Some(&embedding)).await.unwrap();
        add_memory(&project, add("Sana owns project Volans"), Some(&embedding)).await.unwrap();
        let answer = add_memory(&project, add("Volans has Wayne as its main customer"), Some(&embedding)).await.unwrap();
        for filler in [
            "Vivek sits in the Pune office",
            "Vivek plays chess on weekends",
            "Vivek mentors two interns",
            "Vivek reviews designs on Fridays",
            "Orion has Acme as its main customer",
            "Lyra has Globex as its main customer",
            "Draco has Initech as its main customer",
            "Sana sits in the Delhi office",
        ] {
            add_memory(&project, add(filler), Some(&embedding)).await.unwrap();
        }
        let question = "Who is the main customer of the project owned by Vivek's manager?";
        let plain = search_memories_graph(&project, question, &asha, 3, Some(&embedding), History::Current, false, Some(false)).await.unwrap();
        assert!(plain.iter().all(|m| m.id != answer.id), "plain search misses it: {:?}", plain.iter().map(|m| &m.content).collect::<Vec<_>>());
        let hops = search_memories_graph(&project, question, &asha, 3, Some(&embedding), History::Current, false, Some(true)).await.unwrap();
        assert!(hops.iter().any(|m| m.id == answer.id), "two hops reach the answer: {:?}", hops.iter().map(|m| &m.content).collect::<Vec<_>>());
        crate::commands::memory::delete_all(&project, &MemoryScope::default()).await.unwrap();
    }

    #[test]
    fn owner_acl_is_private_only_with_an_owner() {
        assert_eq!(owner_acl("  "), Vec::<String>::new());
        assert_eq!(owner_acl("usr_1"), vec!["usr_1".to_string()]);
    }
}
