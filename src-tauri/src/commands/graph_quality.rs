//! Keeping the knowledge graph trustworthy (plans/reliable-knowledge-graph.md,
//! gaps 4, 5 and 8).
//!
//! - **Contradictions** (`check_conflicts`): a relation that holds one value
//!   at a time (CEO, headquarters, price — the defaults below, plus ontology
//!   relations marked `functional`) stated with different values for the
//!   same subject. When every statement is dated, the newest wins and the
//!   older ones get `valid_to` (kept as history, ranked lower, shown as
//!   ended). Undated disagreements are listed for review.
//! - **Duplicates** (`duplicate_candidates`, `merge_entities`,
//!   `unmerge`, `resolve_duplicates`): pairs that look like one thing (an
//!   alias match, "Acme" vs "Acme Corp", the same sound), of compatible
//!   types, never two different synced rows. A merge moves facts and records
//!   to the entity kept, logs what moved and why, and can be undone. The
//!   model is asked only about the unclear pairs.
//! - **Health** (`health`): how much of the graph is traceable to a source,
//!   how many duplicates and open contradictions there are, placeholders
//!   never filled, orphans.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::commands::knowledge_graph::{canonical_key, ensure_schema, load_ontology, normalize_predicate, phonetic_key, types_compatible};
use crate::commands::source_index::{active_client, project_key, project_xact_lock, sha256_hex, write_lock_for};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS llmwiki_kg_conflicts (
    id          bigserial PRIMARY KEY,
    project_key text        NOT NULL,
    subject_id  bigint      NOT NULL REFERENCES llmwiki_kg_entities(id) ON DELETE CASCADE,
    predicate   text        NOT NULL,
    fact_ids    bigint[]    NOT NULL,
    status      text        NOT NULL DEFAULT 'open',
    resolution  text,
    kept_fact   bigint,
    created_at  timestamptz NOT NULL DEFAULT now(),
    resolved_at timestamptz,
    UNIQUE (project_key, subject_id, predicate, fact_ids)
);
CREATE TABLE IF NOT EXISTS llmwiki_kg_merges (
    id             bigserial PRIMARY KEY,
    project_key    text        NOT NULL,
    kept_id        bigint      NOT NULL,
    merged         jsonb       NOT NULL,
    moved_subject  bigint[]    NOT NULL DEFAULT '{}',
    moved_object   bigint[]    NOT NULL DEFAULT '{}',
    folded         bigint[]    NOT NULL DEFAULT '{}',
    record_keys    text[]      NOT NULL DEFAULT '{}',
    reason         text        NOT NULL DEFAULT '',
    method         text        NOT NULL DEFAULT 'manual',
    created_at     timestamptz NOT NULL DEFAULT now(),
    undone_at      timestamptz
);
CREATE INDEX IF NOT EXISTS llmwiki_kg_merges_project ON llmwiki_kg_merges (project_key, created_at DESC);
CREATE TABLE IF NOT EXISTS llmwiki_kg_merge_decisions (
    project_key text        NOT NULL,
    a_key       text        NOT NULL,
    b_key       text        NOT NULL,
    decision    text        NOT NULL,
    reason      text        NOT NULL DEFAULT '',
    decided_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (project_key, a_key, b_key)
);
"#;

/// Relations that hold one value at a time unless the ontology says more.
pub const DEFAULT_FUNCTIONAL: &[&str] = &[
    "ceo", "chief_executive", "headquarters", "headquartered_in", "hq", "founded", "founded_in", "founded_on", "date_of_birth",
    "born_on", "born_in", "capital", "population", "price", "current_price", "status", "current_status", "owner", "owned_by",
];

async fn schema(client: &tokio_postgres::Client) -> Result<(), String> {
    ensure_schema(client).await?;
    crate::commands::source_index::ensure_once(client, "graph_quality", SCHEMA_SQL).await.map_err(|e| format!("graph quality schema: {e}"))
}

fn db(context: &'static str) -> impl Fn(tokio_postgres::Error) -> String {
    move |e| format!("{context}: {e}")
}

/// The project's one-value relations, as stored predicates.
pub fn functional_predicates(project_path: &str) -> Vec<String> {
    let mut out: Vec<String> = DEFAULT_FUNCTIONAL.iter().map(|p| p.to_string()).collect();
    if let Some(ontology) = load_ontology(project_path) {
        for r in ontology.relations.iter().filter(|r| r.functional) {
            let p = normalize_predicate(&r.name);
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

// ── Contradictions ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ConflictCheck {
    /// Facts closed because a newer dated statement replaced them.
    pub closed: usize,
    /// Disagreements that could not be settled by date (new ones this run).
    pub opened: usize,
}

/// A stated date as YYYY-MM-DD, when there is one.
fn stated_date(value: Option<&str>) -> Option<String> {
    value.and_then(crate::commands::knowledge_graph::cell_date)
}

/// Settle or list disagreements on one-value relations.
pub async fn check_conflicts(project_path: &str) -> Result<ConflictCheck, String> {
    let predicates = functional_predicates(project_path);
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let rows = client
        .query(
            "SELECT f.subject_id, f.predicate, array_agg(f.id ORDER BY f.id), array_agg(f.valid_from ORDER BY f.id), \
                    array_agg(COALESCE(f.object_id::text, lower(f.object_value)) ORDER BY f.id) \
             FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND f.invalid_at IS NULL AND f.valid_to IS NULL \
               AND cardinality(f.acl) = 0 AND f.predicate = ANY($2) \
             GROUP BY f.subject_id, f.predicate \
             HAVING count(DISTINCT COALESCE(f.object_id::text, lower(f.object_value))) > 1 LIMIT 500",
            &[&key, &predicates],
        )
        .await
        .map_err(db("conflict scan failed"))?;
    let mut out = ConflictCheck::default();
    for row in rows {
        let subject: i64 = row.get(0);
        let predicate: String = row.get(1);
        let ids: Vec<i64> = row.get(2);
        let dates: Vec<Option<String>> = row.get(3);
        let objects: Vec<Option<String>> = row.get(4);
        let parsed: Vec<Option<String>> = dates.iter().map(|d| stated_date(d.as_deref())).collect();
        let newest = parsed.iter().flatten().max().cloned();
        let all_dated = parsed.iter().all(Option::is_some);
        let winners: Vec<usize> = (0..ids.len()).filter(|i| parsed[*i] == newest).collect();
        let winner_objects: HashSet<&Option<String>> = winners.iter().map(|i| &objects[*i]).collect();
        if all_dated && winner_objects.len() == 1 {
            // The newest statement wins; older different values end where it starts.
            let until = newest.clone().unwrap_or_default();
            let keep = ids[winners[0]];
            let losers: Vec<i64> = (0..ids.len()).filter(|i| objects[*i] != objects[winners[0]]).map(|i| ids[i]).collect();
            let n = client
                .execute(
                    "UPDATE llmwiki_kg_facts SET valid_to = $2 WHERE id = ANY($1) AND valid_to IS NULL",
                    &[&losers, &until],
                )
                .await
                .map_err(db("conflict close failed"))?;
            out.closed += n as usize;
            client
                .execute(
                    "INSERT INTO llmwiki_kg_conflicts (project_key, subject_id, predicate, fact_ids, status, resolution, kept_fact, resolved_at) \
                     VALUES ($1,$2,$3,$4,'resolved','newer',$5,now()) ON CONFLICT (project_key, subject_id, predicate, fact_ids) \
                     DO UPDATE SET status = 'resolved', resolution = 'newer', kept_fact = EXCLUDED.kept_fact, resolved_at = now()",
                    &[&key, &subject, &predicate, &ids, &keep],
                )
                .await
                .map_err(db("conflict record failed"))?;
        } else {
            let n = client
                .execute(
                    "INSERT INTO llmwiki_kg_conflicts (project_key, subject_id, predicate, fact_ids) VALUES ($1,$2,$3,$4) \
                     ON CONFLICT (project_key, subject_id, predicate, fact_ids) DO NOTHING",
                    &[&key, &subject, &predicate, &ids],
                )
                .await
                .map_err(db("conflict record failed"))?;
            out.opened += n as usize;
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub id: i64,
    pub subject: String,
    pub predicate: String,
    pub status: String,
    pub resolution: Option<String>,
    /// [{factId, value, date, statement, sources}]
    pub statements: Vec<Value>,
}

pub async fn list_conflicts(project_path: &str, include_resolved: bool) -> Result<Vec<Conflict>, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let rows = client
        .query(
            "SELECT c.id, n.name, c.predicate, c.status, c.resolution, c.fact_ids FROM llmwiki_kg_conflicts c \
             JOIN llmwiki_kg_entities n ON n.id = c.subject_id WHERE c.project_key = $1 AND ($2 OR c.status = 'open') \
             ORDER BY c.status, c.created_at DESC LIMIT 200",
            &[&key, &include_resolved],
        )
        .await
        .map_err(db("conflict list failed"))?;
    let mut out = Vec::new();
    for r in rows {
        let ids: Vec<i64> = r.get(5);
        let facts = client
            .query(
                "SELECT f.id, COALESCE(o.name, f.object_value), f.valid_from, f.valid_to, f.statement, \
                        (SELECT array_agg(DISTINCT e.source_path) FROM llmwiki_kg_evidence e WHERE e.fact_id = f.id AND e.retired_at IS NULL) \
                 FROM llmwiki_kg_facts f LEFT JOIN llmwiki_kg_entities o ON o.id = f.object_id WHERE f.id = ANY($1) ORDER BY f.valid_from NULLS FIRST, f.id",
                &[&ids],
            )
            .await
            .map_err(db("conflict facts failed"))?;
        out.push(Conflict {
            id: r.get(0),
            subject: r.get(1),
            predicate: r.get(2),
            status: r.get(3),
            resolution: r.get(4),
            statements: facts
                .iter()
                .map(|f| {
                    json!({ "factId": f.get::<_, i64>(0), "value": f.get::<_, Option<String>>(1), "date": f.get::<_, Option<String>>(2),
                            "until": f.get::<_, Option<String>>(3), "statement": f.get::<_, String>(4),
                            "sources": f.get::<_, Option<Vec<String>>>(5).unwrap_or_default() })
                })
                .collect(),
        });
    }
    Ok(out)
}

/// Settle an open disagreement by hand: `keep` stays current, the others end.
pub async fn resolve_conflict(project_path: &str, conflict_id: i64, keep: i64) -> Result<(), String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let row = client
        .query_opt("SELECT fact_ids FROM llmwiki_kg_conflicts WHERE id = $1 AND project_key = $2", &[&conflict_id, &key])
        .await
        .map_err(db("conflict lookup failed"))?
        .ok_or_else(|| format!("unknown conflict {conflict_id}"))?;
    let ids: Vec<i64> = row.get(0);
    if !ids.contains(&keep) {
        return Err("keep must be one of the conflict's facts".into());
    }
    let others: Vec<i64> = ids.into_iter().filter(|i| *i != keep).collect();
    let today = chrono::Utc::now().date_naive().to_string();
    client
        .execute("UPDATE llmwiki_kg_facts SET valid_to = $2 WHERE id = ANY($1) AND valid_to IS NULL", &[&others, &today])
        .await
        .map_err(db("conflict close failed"))?;
    client
        .execute(
            "UPDATE llmwiki_kg_conflicts SET status = 'resolved', resolution = 'chosen', kept_fact = $2, resolved_at = now() WHERE id = $1",
            &[&conflict_id, &keep],
        )
        .await
        .map_err(db("conflict update failed"))?;
    Ok(())
}

// ── Duplicates and merges ───────────────────────────────────────────────

const COMPANY_SUFFIXES: &[&str] = &[
    "inc", "incorporated", "ltd", "limited", "llc", "llp", "plc", "corp", "corporation", "co", "company", "gmbh", "ag", "sa", "sas", "bv", "nv",
    "pvt", "private", "group", "holdings", "the",
];

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub a: i64,
    pub a_name: String,
    pub a_type: String,
    pub b: i64,
    pub b_name: String,
    pub b_type: String,
    /// alias, suffix, sound
    pub signal: String,
    pub score: f64,
}

#[derive(Debug, Clone)]
struct EntityRow {
    id: i64,
    name: String,
    canonical: String,
    entity_type: String,
    alias_keys: Vec<String>,
    mentions: i32,
    /// "record <connector> <table>" when the entity is a synced row.
    row_table: Option<String>,
}

/// Name without company suffixes ("acme corp" → "acme").
fn core_name(canonical: &str) -> String {
    canonical.split_whitespace().filter(|w| !COMPANY_SUFFIXES.contains(w)).collect::<Vec<_>>().join(" ")
}

/// Why two entities look like one thing, and how sure that is.
fn signal(a: &EntityRow, b: &EntityRow) -> Option<(&'static str, f64)> {
    if !types_compatible(&a.entity_type, &b.entity_type) {
        return None;
    }
    // Two different rows are two different things, whatever they are called.
    if a.row_table.is_some() && b.row_table.is_some() {
        return None;
    }
    if a.alias_keys.contains(&b.canonical) || b.alias_keys.contains(&a.canonical) || a.alias_keys.iter().any(|k| b.alias_keys.contains(k)) {
        return Some(("alias", 0.95));
    }
    let (ca, cb) = (core_name(&a.canonical), core_name(&b.canonical));
    if !ca.is_empty() && ca == cb && ca.len() >= 3 {
        return Some(("suffix", 0.9));
    }
    if a.canonical.len() >= 5 && b.canonical.len() >= 5 && phonetic_key(&a.canonical) == phonetic_key(&b.canonical) {
        return Some(("sound", 0.7));
    }
    None
}

fn decision_key(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Pairs that look like one thing, best first (not ones already decided).
pub async fn duplicate_candidates(project_path: &str, limit: usize) -> Result<Vec<Candidate>, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let rows = client
        .query(
            "SELECT n.id, n.name, n.canonical_key, n.entity_type, n.alias_keys, n.mention_count, \
                    (SELECT split_part(r.record_key, ' ', 1) || ' ' || split_part(r.record_key, ' ', 2) || ' ' || split_part(r.record_key, ' ', 3) \
                       FROM llmwiki_kg_records r WHERE r.project_key = n.project_key AND r.entity_id = n.id AND r.record_key LIKE 'record %' LIMIT 1) \
             FROM llmwiki_kg_entities n WHERE n.project_key = $1 AND cardinality(n.acl) = 0 AND n.entity_type <> 'dataset_table' \
             ORDER BY n.mention_count DESC LIMIT 20000",
            &[&key],
        )
        .await
        .map_err(db("entity scan failed"))?;
    let entities: Vec<EntityRow> = rows
        .iter()
        .map(|r| EntityRow {
            id: r.get(0),
            name: r.get(1),
            canonical: r.get(2),
            entity_type: r.get(3),
            alias_keys: r.get(4),
            mentions: r.get(5),
            row_table: r.get(6),
        })
        .collect();
    let decided: HashSet<(String, String)> = client
        .query("SELECT a_key, b_key FROM llmwiki_kg_merge_decisions WHERE project_key = $1", &[&key])
        .await
        .map_err(db("decisions failed"))?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    // Block by core name, sound and alias so only plausible pairs are compared.
    let mut blocks: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, e) in entities.iter().enumerate() {
        let core = core_name(&e.canonical);
        let mut keys: Vec<String> = vec![format!("c:{core}"), format!("p:{}", phonetic_key(&e.canonical)), format!("c:{}", e.canonical)];
        keys.extend(e.alias_keys.iter().map(|k| format!("c:{k}")));
        for k in keys {
            if k.len() > 4 {
                blocks.entry(k).or_default().push(i);
            }
        }
    }
    let mut seen: HashSet<(i64, i64)> = HashSet::new();
    let mut out = Vec::new();
    for members in blocks.values().filter(|m| m.len() > 1 && m.len() < 50) {
        for (x, &i) in members.iter().enumerate() {
            for &j in &members[x + 1..] {
                let (a, b) = (&entities[i], &entities[j]);
                let pair = (a.id.min(b.id), a.id.max(b.id));
                if a.id == b.id || !seen.insert(pair) || decided.contains(&decision_key(&a.canonical, &b.canonical)) {
                    continue;
                }
                if let Some((signal, score)) = signal(a, b) {
                    // The better-known entity first: it is the one kept.
                    let (a, b) = if a.mentions >= b.mentions { (a, b) } else { (b, a) };
                    out.push(Candidate {
                        a: a.id,
                        a_name: a.name.clone(),
                        a_type: a.entity_type.clone(),
                        b: b.id,
                        b_name: b.name.clone(),
                        b_type: b.entity_type.clone(),
                        signal: signal.to_string(),
                        score,
                    });
                }
            }
        }
    }
    out.sort_by(|x, y| y.score.partial_cmp(&x.score).unwrap_or(std::cmp::Ordering::Equal).then(x.a.cmp(&y.a)));
    out.truncate(limit);
    Ok(out)
}

/// The key a fact is deduplicated by (as `store_extractions` computes it).
fn fact_key(subject: i64, predicate: &str, object_id: Option<i64>, object_value: Option<&str>) -> String {
    sha256_hex(&format!("{subject}|{predicate}|{}", object_id.map(|id| id.to_string()).unwrap_or_else(|| canonical_key(object_value.unwrap_or("")))))
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MergeOutcome {
    pub merge_id: i64,
    pub kept: i64,
    pub moved: usize,
    /// Facts the kept entity already stated: their evidence joined it.
    pub folded: usize,
}

/// Merge `merge` into `keep`: its facts, records and names move; it is
/// removed; the merge is logged (with `reason`) so it can be undone.
pub async fn merge_entities(project_path: &str, keep: i64, merge: i64, reason: &str, method: &str) -> Result<MergeOutcome, String> {
    if keep == merge {
        return Err("cannot merge an entity into itself".into());
    }
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let _guard = write_lock_for(&key).lock_owned().await;
    client.batch_execute("BEGIN").await.map_err(db("merge transaction failed"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result = merge_inner(&client, &key, keep, merge, reason, method).await;
    match result {
        Ok(out) => {
            client.batch_execute("COMMIT").await.map_err(db("merge commit failed"))?;
            Ok(out)
        }
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Err(err)
        }
    }
}

/// Move one entity's facts (as subject and as object) onto another;
/// returns (moved as subject, moved as object, folded).
async fn move_facts(client: &tokio_postgres::Client, key: &str, from: i64, to: i64, only: Option<&[i64]>) -> Result<(Vec<i64>, Vec<i64>, Vec<i64>), String> {
    let mut moved_subject = Vec::new();
    let mut moved_object = Vec::new();
    let mut folded = Vec::new();
    let facts = client
        .query(
            "SELECT id, subject_id, predicate, object_id, object_value FROM llmwiki_kg_facts WHERE project_key = $1 AND (subject_id = $2 OR object_id = $2)",
            &[&key, &from],
        )
        .await
        .map_err(db("merge facts failed"))?;
    for f in facts {
        let id: i64 = f.get(0);
        if only.is_some_and(|o| !o.contains(&id)) {
            continue;
        }
        let mut subject: i64 = f.get(1);
        let predicate: String = f.get(2);
        let mut object: Option<i64> = f.get(3);
        let value: Option<String> = f.get(4);
        let as_subject = subject == from;
        if subject == from {
            subject = to;
        }
        if object == Some(from) {
            object = Some(to);
        }
        if object == Some(subject) {
            // "A related_to B" where B becomes A: nothing left to say.
            client.execute("DELETE FROM llmwiki_kg_facts WHERE id = $1", &[&id]).await.map_err(db("merge facts failed"))?;
            folded.push(id);
            continue;
        }
        let new_key = fact_key(subject, &predicate, object, value.as_deref());
        let existing: Option<i64> = client
            .query_opt("SELECT id FROM llmwiki_kg_facts WHERE project_key = $1 AND fact_key = $2 AND id <> $3", &[&key, &new_key, &id])
            .await
            .map_err(db("merge facts failed"))?
            .map(|r| r.get(0));
        match existing {
            Some(other) => {
                // The kept entity already says this: its evidence joins that fact.
                client
                    .execute(
                        "INSERT INTO llmwiki_kg_evidence (fact_id, project_key, source_path, chunk_index, quote, chunk_hash, retired_at) \
                         SELECT $2, project_key, source_path, chunk_index, quote, chunk_hash, retired_at FROM llmwiki_kg_evidence WHERE fact_id = $1 \
                         ON CONFLICT DO NOTHING",
                        &[&id, &other],
                    )
                    .await
                    .map_err(db("merge evidence failed"))?;
                client.execute("DELETE FROM llmwiki_kg_facts WHERE id = $1", &[&id]).await.map_err(db("merge facts failed"))?;
                folded.push(id);
            }
            None => {
                client
                    .execute(
                        "UPDATE llmwiki_kg_facts SET subject_id = $2, object_id = $3, fact_key = $4 WHERE id = $1",
                        &[&id, &subject, &object, &new_key],
                    )
                    .await
                    .map_err(db("merge facts failed"))?;
                if as_subject {
                    moved_subject.push(id);
                } else {
                    moved_object.push(id);
                }
            }
        }
    }
    Ok((moved_subject, moved_object, folded))
}

async fn merge_inner(client: &tokio_postgres::Client, key: &str, keep: i64, merge: i64, reason: &str, method: &str) -> Result<MergeOutcome, String> {
    let fetch = |id: i64| async move {
        client
            .query_opt(
                "SELECT name, entity_type, aliases, alias_keys, description, mention_count, canonical_key FROM llmwiki_kg_entities WHERE id = $1 AND project_key = $2",
                &[&id, &key],
            )
            .await
            .map_err(db("merge lookup failed"))?
            .ok_or_else(|| format!("unknown entity {id}"))
    };
    let kept = fetch(keep).await?;
    let gone = fetch(merge).await?;
    let gone_name: String = gone.get(0);
    let gone_aliases: Vec<String> = gone.get(2);
    let snapshot = json!({
        "id": merge, "name": gone_name, "entityType": gone.get::<_, String>(1), "aliases": gone_aliases,
        "aliasKeys": gone.get::<_, Vec<String>>(3), "description": gone.get::<_, String>(4), "mentionCount": gone.get::<_, i32>(5),
        "canonicalKey": gone.get::<_, String>(6),
        "keptAliasesBefore": kept.get::<_, Vec<String>>(2), "keptAliasKeysBefore": kept.get::<_, Vec<String>>(3),
    });
    let (moved_subject, moved_object, folded) = move_facts(client, key, merge, keep, None).await?;
    let record_keys: Vec<String> = client
        .query("UPDATE llmwiki_kg_records SET entity_id = $2 WHERE project_key = $3 AND entity_id = $1 RETURNING record_key", &[&merge, &keep, &key])
        .await
        .map_err(db("merge records failed"))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    // Its names become the kept entity's aliases.
    let mut names: Vec<String> = vec![gone_name.clone()];
    names.extend(gone_aliases.iter().cloned());
    let keys: Vec<String> = names.iter().map(|n| canonical_key(n)).filter(|k| !k.is_empty()).collect();
    // Memories about the merged entity are now about the kept one.
    client
        .execute(
            "INSERT INTO llmwiki_kg_memory_links (memory_id, entity_id) SELECT memory_id, $2 FROM llmwiki_kg_memory_links WHERE entity_id = $1 ON CONFLICT DO NOTHING",
            &[&merge, &keep],
        )
        .await
        .map_err(db("merge memory links failed"))?;
    client.execute("DELETE FROM llmwiki_kg_entities WHERE id = $1", &[&merge]).await.map_err(db("merge delete failed"))?;
    client
        .execute(
            "UPDATE llmwiki_kg_entities SET aliases = ARRAY(SELECT DISTINCT unnest(aliases || $2::text[])), \
             alias_keys = ARRAY(SELECT DISTINCT unnest(alias_keys || $3::text[])), mention_count = mention_count + $4, \
             search_text = name || ' ' || array_to_string(ARRAY(SELECT DISTINCT unnest(aliases || $2::text[])), ' '), updated_at = now() WHERE id = $1",
            &[&keep, &names, &keys, &gone.get::<_, i32>(5)],
        )
        .await
        .map_err(db("merge update failed"))?;
    let merge_id: i64 = client
        .query_one(
            "INSERT INTO llmwiki_kg_merges (project_key, kept_id, merged, moved_subject, moved_object, folded, record_keys, reason, method) \
             VALUES ($1,$2,$3::text::jsonb,$4,$5,$6,$7,$8,$9) RETURNING id",
            &[&key, &keep, &snapshot.to_string(), &moved_subject, &moved_object, &folded, &record_keys, &reason, &method],
        )
        .await
        .map_err(db("merge log failed"))?
        .get(0);
    Ok(MergeOutcome { merge_id, kept: keep, moved: moved_subject.len() + moved_object.len(), folded: folded.len() })
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnmergeOutcome {
    pub restored: i64,
    pub moved_back: usize,
    /// Facts folded into the kept entity's own at merge time stay with it.
    pub not_restored: usize,
}

/// Undo a merge: the merged entity comes back (new id) with the facts and
/// records that moved, and the kept entity loses the names it gained.
pub async fn unmerge(project_path: &str, merge_id: i64) -> Result<UnmergeOutcome, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let _guard = write_lock_for(&key).lock_owned().await;
    client.batch_execute("BEGIN").await.map_err(db("unmerge transaction failed"))?;
    if let Err(err) = project_xact_lock(&client, &key).await {
        let _ = client.batch_execute("ROLLBACK").await;
        return Err(format!("project lock failed: {err}"));
    }
    let result = async {
        let row = client
            .query_opt(
                "SELECT kept_id, merged::text, moved_subject, moved_object, folded, record_keys FROM llmwiki_kg_merges \
                 WHERE id = $1 AND project_key = $2 AND undone_at IS NULL",
                &[&merge_id, &key],
            )
            .await
            .map_err(db("unmerge lookup failed"))?
            .ok_or_else(|| format!("no merge {merge_id} to undo"))?;
        let kept: i64 = row.get(0);
        let snap: Value = serde_json::from_str(&row.get::<_, String>(1)).map_err(|e| e.to_string())?;
        let moved: Vec<i64> = row.get::<_, Vec<i64>>(2).into_iter().chain(row.get::<_, Vec<i64>>(3)).collect();
        let folded: Vec<i64> = row.get(4);
        let record_keys: Vec<String> = row.get(5);
        let text = |k: &str| snap[k].as_str().unwrap_or_default().to_string();
        let list = |k: &str| -> Vec<String> { snap[k].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default() };
        let restored: i64 = client
            .query_one(
                "INSERT INTO llmwiki_kg_entities (project_key, canonical_key, name, entity_type, aliases, alias_keys, description, search_text, mention_count) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$3 || ' ' || array_to_string($5::text[], ' '),$8) RETURNING id",
                &[&key, &text("canonicalKey"), &text("name"), &text("entityType"), &list("aliases"), &list("aliasKeys"), &text("description"), &(snap["mentionCount"].as_i64().unwrap_or(1) as i32)],
            )
            .await
            .map_err(db("unmerge restore failed"))?
            .get(0);
        let (s, o, _) = move_facts(&client, &key, kept, restored, Some(&moved)).await?;
        client
            .execute("UPDATE llmwiki_kg_records SET entity_id = $2 WHERE project_key = $3 AND record_key = ANY($1)", &[&record_keys, &restored, &key])
            .await
            .map_err(db("unmerge records failed"))?;
        client
            .execute(
                "UPDATE llmwiki_kg_entities SET aliases = $2, alias_keys = $3, search_text = name || ' ' || array_to_string($2::text[], ' '), updated_at = now() WHERE id = $1",
                &[&kept, &list("keptAliasesBefore"), &list("keptAliasKeysBefore")],
            )
            .await
            .map_err(db("unmerge names failed"))?;
        client.execute("UPDATE llmwiki_kg_merges SET undone_at = now() WHERE id = $1", &[&merge_id]).await.map_err(db("unmerge log failed"))?;
        // Not proposed again.
        let (a, b) = decision_key(&text("canonicalKey"), &client.query_one("SELECT canonical_key FROM llmwiki_kg_entities WHERE id = $1", &[&kept]).await.map_err(db("unmerge failed"))?.get::<_, String>(0));
        client
            .execute(
                "INSERT INTO llmwiki_kg_merge_decisions (project_key, a_key, b_key, decision, reason) VALUES ($1,$2,$3,'different','merge undone') \
                 ON CONFLICT (project_key, a_key, b_key) DO UPDATE SET decision = 'different', reason = 'merge undone', decided_at = now()",
                &[&key, &a, &b],
            )
            .await
            .map_err(db("unmerge decision failed"))?;
        Ok::<_, String>(UnmergeOutcome { restored, moved_back: s.len() + o.len(), not_restored: folded.len() })
    }
    .await;
    match result {
        Ok(out) => {
            client.batch_execute("COMMIT").await.map_err(db("unmerge commit failed"))?;
            Ok(out)
        }
        Err(err) => {
            let _ = client.batch_execute("ROLLBACK").await;
            Err(err)
        }
    }
}

/// Record that two entities are different, so they are not proposed again.
pub async fn keep_apart(project_path: &str, a: i64, b: i64, reason: &str) -> Result<(), String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let names = client
        .query("SELECT canonical_key FROM llmwiki_kg_entities WHERE project_key = $1 AND id = ANY($2)", &[&key, &vec![a, b]])
        .await
        .map_err(db("keep apart failed"))?;
    if names.len() != 2 {
        return Err("unknown entity".into());
    }
    let (x, y) = decision_key(&names[0].get::<_, String>(0), &names[1].get::<_, String>(0));
    client
        .execute(
            "INSERT INTO llmwiki_kg_merge_decisions (project_key, a_key, b_key, decision, reason) VALUES ($1,$2,$3,'different',$4) \
             ON CONFLICT (project_key, a_key, b_key) DO UPDATE SET decision = 'different', reason = EXCLUDED.reason, decided_at = now()",
            &[&key, &x, &y, &reason],
        )
        .await
        .map_err(db("keep apart failed"))?;
    Ok(())
}

pub async fn list_merges(project_path: &str) -> Result<Vec<Value>, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let rows = client
        .query(
            "SELECT m.id, m.kept_id, k.name, m.merged->>'name', m.reason, m.method, to_char(m.created_at, 'YYYY-MM-DD HH24:MI'), \
                    cardinality(m.moved_subject) + cardinality(m.moved_object), cardinality(m.folded), m.undone_at IS NOT NULL \
             FROM llmwiki_kg_merges m LEFT JOIN llmwiki_kg_entities k ON k.id = m.kept_id WHERE m.project_key = $1 ORDER BY m.created_at DESC LIMIT 200",
            &[&key],
        )
        .await
        .map_err(db("merge list failed"))?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({ "id": r.get::<_, i64>(0), "keptId": r.get::<_, i64>(1), "kept": r.get::<_, Option<String>>(2), "merged": r.get::<_, Option<String>>(3),
                    "reason": r.get::<_, String>(4), "method": r.get::<_, String>(5), "at": r.get::<_, Option<String>>(6),
                    "moved": r.get::<_, i32>(7), "folded": r.get::<_, i32>(8), "undone": r.get::<_, bool>(9) })
        })
        .collect())
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Verdict {
    a: i64,
    b: i64,
    same: bool,
    #[serde(default)]
    confidence: f64,
    #[serde(default)]
    reason: String,
}

/// A few facts about an entity, for the model to judge by.
async fn brief(client: &tokio_postgres::Client, id: i64) -> Result<Value, String> {
    let e = client
        .query_one("SELECT name, entity_type, description, aliases FROM llmwiki_kg_entities WHERE id = $1", &[&id])
        .await
        .map_err(db("brief failed"))?;
    let facts: Vec<String> = client
        .query("SELECT statement FROM llmwiki_kg_facts WHERE (subject_id = $1 OR object_id = $1) AND invalid_at IS NULL ORDER BY confidence DESC, id LIMIT 4", &[&id])
        .await
        .map_err(db("brief failed"))?
        .iter()
        .map(|r| r.get(0))
        .collect();
    Ok(json!({ "id": id, "name": e.get::<_, String>(0), "type": e.get::<_, String>(1), "description": e.get::<_, String>(2), "aliases": e.get::<_, Vec<String>>(3), "facts": facts }))
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolveOutcome {
    pub reviewed: usize,
    pub merged: Vec<Value>,
    pub kept_apart: usize,
    /// Judged the same but not merged (dry run, or below the bar).
    pub suggested: Vec<Value>,
    /// Pairs judged different: kept apart when applied, else just reported.
    pub different: Vec<Value>,
}

/// Ask the model about likely duplicates. Clear alias/suffix pairs it agrees
/// with (confidence ≥ 0.85) are merged when `apply`; pairs it calls
/// different are kept apart; the rest are suggestions.
pub async fn resolve_duplicates(project_path: &str, llm: &crate::agent::provider::LlmConfig, apply: bool, limit: usize) -> Result<ResolveOutcome, String> {
    let candidates = duplicate_candidates(project_path, limit.clamp(1, 40)).await?;
    let mut out = ResolveOutcome::default();
    if candidates.is_empty() {
        return Ok(out);
    }
    let client = active_client().await?;
    let mut pairs = Vec::new();
    for c in &candidates {
        pairs.push(json!({ "a": brief(&client, c.a).await?, "b": brief(&client, c.b).await?, "signal": c.signal }));
    }
    drop(client);
    let prompt = format!(
        "Each item is two knowledge-graph entities that might be the same real-world thing. Judge each pair from the names, types, descriptions and facts. \
         Say same=true only when they clearly refer to one thing (a company and its legal name, a person and their full name); different people or \
         companies who share a name, a product and its maker, a place and an organisation named after it are different. \
         Reply with JSON only: {{\"verdicts\": [{{\"a\": <id>, \"b\": <id>, \"same\": true|false, \"confidence\": 0..1, \"reason\": \"short\"}}]}}\n\n{}",
        serde_json::to_string_pretty(&pairs).unwrap_or_default()
    );
    let client_llm = crate::agent::provider::LlmClient::new(llm.clone())?.structured_task_config(2_000);
    let raw = client_llm.generate_text("You judge whether two records name the same thing. Reply with JSON only.", &prompt, &[]).await?;
    let json_text = raw.find('{').and_then(|s| raw.rfind('}').map(|e| &raw[s..=e])).ok_or("the model gave no JSON")?;
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        verdicts: Vec<Verdict>,
    }
    let reply: Reply = serde_json::from_str(json_text).map_err(|e| format!("model reply: {e}"))?;
    let known: BTreeMap<(i64, i64), &Candidate> = candidates.iter().map(|c| ((c.a, c.b), c)).collect();
    for v in reply.verdicts {
        let Some(c) = known.get(&(v.a, v.b)).or_else(|| known.get(&(v.b, v.a))) else { continue };
        out.reviewed += 1;
        let item = json!({ "keep": c.a_name, "merge": c.b_name, "signal": c.signal, "confidence": v.confidence, "reason": v.reason });
        if v.same && v.confidence >= 0.85 && apply {
            match merge_entities(project_path, c.a, c.b, &format!("{} ({}): {}", c.signal, v.confidence, v.reason), "llm").await {
                Ok(m) => out.merged.push(json!({ "mergeId": m.merge_id, "detail": item })),
                Err(err) => out.suggested.push(json!({ "error": err, "detail": item })),
            }
        } else if v.same {
            out.suggested.push(item);
        } else if v.confidence >= 0.7 {
            // A dry run only reports; it decides nothing.
            if apply {
                keep_apart(project_path, c.a, c.b, &v.reason).await?;
                out.kept_apart += 1;
            }
            out.different.push(item);
        }
    }
    Ok(out)
}

// ── Health ──────────────────────────────────────────────────────────────

/// How trustworthy the graph is right now.
pub async fn health(project_path: &str) -> Result<Value, String> {
    let key = project_key(project_path);
    let client = active_client().await?;
    schema(&client).await?;
    let one = |sql: &'static str| {
        let client = client.clone();
        let key = key.clone();
        async move { client.query_one(sql, &[&key]).await.map(|r| r.get::<_, i64>(0)).map_err(db("health failed")) }
    };
    let entities = one("SELECT count(*) FROM llmwiki_kg_entities WHERE project_key = $1").await?;
    let current = one("SELECT count(*) FROM llmwiki_kg_facts WHERE project_key = $1 AND invalid_at IS NULL").await?;
    let with_evidence = one(
        "SELECT count(*) FROM llmwiki_kg_facts f WHERE f.project_key = $1 AND f.invalid_at IS NULL \
         AND EXISTS (SELECT 1 FROM llmwiki_kg_evidence e WHERE e.fact_id = f.id AND e.retired_at IS NULL)",
    )
    .await?;
    let ended = one("SELECT count(*) FROM llmwiki_kg_facts WHERE project_key = $1 AND invalid_at IS NULL AND valid_to IS NOT NULL").await?;
    let history = one("SELECT count(*) FROM llmwiki_kg_facts WHERE project_key = $1 AND invalid_at IS NOT NULL").await?;
    let open_conflicts = one("SELECT count(*) FROM llmwiki_kg_conflicts WHERE project_key = $1 AND status = 'open'").await?;
    let placeholders = one(
        "SELECT count(*) FROM llmwiki_kg_records r WHERE r.project_key = $1 AND r.record_key LIKE 'record %' \
         AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_facts f WHERE f.subject_id = r.entity_id AND f.predicate = 'listed_in')",
    )
    .await?;
    let orphans = one(
        "SELECT count(*) FROM llmwiki_kg_entities n WHERE n.project_key = $1 \
         AND NOT EXISTS (SELECT 1 FROM llmwiki_kg_facts f WHERE (f.subject_id = n.id OR f.object_id = n.id) AND f.invalid_at IS NULL)",
    )
    .await?;
    let merges = one("SELECT count(*) FROM llmwiki_kg_merges WHERE project_key = $1 AND undone_at IS NULL").await?;
    let by_origin = client
        .query(
            "SELECT CASE WHEN model = 'records' THEN 'records' WHEN source_path LIKE 'conversations/%' THEN 'conversations' ELSE 'documents' END, count(*), sum(facts) \
             FROM llmwiki_kg_sources WHERE project_key = $1 GROUP BY 1 ORDER BY 1",
            &[&key],
        )
        .await
        .map_err(db("health failed"))?
        .iter()
        .map(|r| (r.get::<_, String>(0), json!({ "sources": r.get::<_, i64>(1), "facts": r.get::<_, Option<i64>>(2).unwrap_or(0) })))
        .collect::<serde_json::Map<String, Value>>();
    drop(client);
    let duplicates = duplicate_candidates(project_path, 200).await?.len();
    let coverage = if current > 0 { (with_evidence as f64 / current as f64 * 1000.0).round() / 10.0 } else { 100.0 };
    Ok(json!({
        "entities": entities,
        "currentFacts": current,
        "provenanceCoverage": coverage,
        "factsWithoutSource": current - with_evidence,
        "endedFacts": ended,
        "historyFacts": history,
        "openConflicts": open_conflicts,
        "duplicateCandidates": duplicates,
        "placeholders": placeholders,
        "orphanEntities": orphans,
        "merges": merges,
        "byOrigin": by_origin,
        "functionalRelations": functional_predicates(project_path),
    }))
}

// ── Desktop commands (the web app reaches the same through the bridge) ───

#[tauri::command]
pub async fn kg_health(project_path: String) -> Result<Value, String> {
    crate::panic_guard::run_guarded_async("kg_health", async move { health(&project_path).await }).await
}

#[tauri::command]
pub async fn kg_conflicts(project_path: String, check: Option<bool>) -> Result<Value, String> {
    crate::panic_guard::run_guarded_async("kg_conflicts", async move {
        let checked = if check.unwrap_or(false) { Some(check_conflicts(&project_path).await?) } else { None };
        Ok(json!({ "checked": checked, "conflicts": list_conflicts(&project_path, false).await? }))
    })
    .await
}

#[tauri::command]
pub async fn kg_resolve_conflict(project_path: String, conflict_id: i64, keep_fact: i64) -> Result<(), String> {
    crate::panic_guard::run_guarded_async("kg_resolve_conflict", async move { resolve_conflict(&project_path, conflict_id, keep_fact).await }).await
}

#[tauri::command]
pub async fn kg_duplicates(project_path: String) -> Result<Value, String> {
    crate::panic_guard::run_guarded_async("kg_duplicates", async move {
        Ok(json!({ "candidates": duplicate_candidates(&project_path, 100).await?, "merges": list_merges(&project_path).await? }))
    })
    .await
}

#[tauri::command]
pub async fn kg_merge_entities(project_path: String, keep: i64, merge: i64, reason: Option<String>) -> Result<MergeOutcome, String> {
    crate::panic_guard::run_guarded_async("kg_merge_entities", async move { merge_entities(&project_path, keep, merge, reason.as_deref().unwrap_or(""), "manual").await }).await
}

#[tauri::command]
pub async fn kg_unmerge(project_path: String, merge_id: i64) -> Result<UnmergeOutcome, String> {
    crate::panic_guard::run_guarded_async("kg_unmerge", async move { unmerge(&project_path, merge_id).await }).await
}

#[tauri::command]
pub async fn kg_keep_apart(project_path: String, a: i64, b: i64) -> Result<(), String> {
    crate::panic_guard::run_guarded_async("kg_keep_apart", async move { keep_apart(&project_path, a, b, "kept apart by hand").await }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, name: &str, kind: &str, aliases: &[&str], record: bool) -> EntityRow {
        EntityRow {
            id,
            name: name.into(),
            canonical: canonical_key(name),
            entity_type: kind.into(),
            alias_keys: aliases.iter().map(|a| canonical_key(a)).collect(),
            mentions: 1,
            row_table: record.then(|| "record crm customers".to_string()),
        }
    }

    #[test]
    fn duplicates_need_a_signal_and_compatible_types() {
        assert_eq!(signal(&row(1, "Acme Corp", "organization", &[], false), &row(2, "Acme", "customer", &[], false)).map(|s| s.0), Some("suffix"));
        assert_eq!(signal(&row(1, "IBM", "organization", &["International Business Machines"], false), &row(2, "International Business Machines", "company", &[], false)).map(|s| s.0), Some("alias"));
        assert_eq!(signal(&row(1, "Jonathon Smyth", "person", &[], false), &row(2, "Jonathan Smith", "person", &[], false)).map(|s| s.0), None, "different sounds stay apart");
        assert!(signal(&row(1, "Mercury", "concept", &[], false), &row(2, "Mercury Inc", "organization", &[], false)).is_none(), "a planet is not a company");
        assert!(signal(&row(1, "Acme", "customer", &[], true), &row(2, "Acme Ltd", "customer", &[], true)).is_none(), "two rows are two things");
        assert_eq!(core_name("the acme holdings"), "acme");
    }

    #[test]
    fn fact_keys_match_the_graph_writer() {
        assert_eq!(fact_key(1, "ceo", Some(5), None), sha256_hex("1|ceo|5"));
        assert_eq!(fact_key(1, "price", None, Some("10 EUR")), sha256_hex("1|price|10 eur"));
        assert!(DEFAULT_FUNCTIONAL.contains(&"headquarters"));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn conflicts_merges_and_health_against_postgres() {
        use crate::commands::source_index::{set_active_config, SourceIndexConfig};
        let Ok(url) = std::env::var("LLM_WIKI_TEST_PG_URL") else {
            return;
        };
        set_active_config(Some(SourceIndexConfig { enabled: true, postgres_url: url, ..Default::default() }));
        let dir = std::env::temp_dir().join(format!("llm-wiki-quality-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().to_string();
        let key = project_key(&project);
        let client = active_client().await.unwrap();
        schema(&client).await.unwrap();
        let entity = |name: &'static str, kind: &'static str| {
            let client = client.clone();
            let key = key.clone();
            async move {
                client
                    .query_one(
                        "INSERT INTO llmwiki_kg_entities (project_key, canonical_key, name, entity_type, search_text, mention_count) VALUES ($1,$2,$3,$4,$3,1) RETURNING id",
                        &[&key, &canonical_key(name), &name, &kind],
                    )
                    .await
                    .unwrap()
                    .get::<_, i64>(0)
            }
        };
        let fact = |s: i64, p: &'static str, o: Option<i64>, v: Option<&'static str>, date: Option<&'static str>, source: &'static str| {
            let client = client.clone();
            let key = key.clone();
            async move {
                let id: i64 = client
                    .query_one(
                        "INSERT INTO llmwiki_kg_facts (project_key, fact_key, subject_id, predicate, object_id, object_value, statement, valid_from) \
                         VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
                        &[&key, &fact_key(s, p, o, v), &s, &p, &o, &v, &format!("{s} {p} {o:?}{v:?}"), &date],
                    )
                    .await
                    .unwrap()
                    .get(0);
                client
                    .execute("INSERT INTO llmwiki_kg_evidence (fact_id, project_key, source_path, chunk_index, quote, chunk_hash) VALUES ($1,$2,$3,0,'',$4)", &[&id, &key, &source, &format!("h{id}")])
                    .await
                    .unwrap();
                id
            }
        };
        let acme = entity("Acme Corp", "organization").await;
        let acme2 = entity("Acme", "organization").await;
        let ann = entity("Ann Lee", "person").await;
        let bo = entity("Bo Chen", "person").await;
        let globex = entity("Globex", "organization").await;
        // Two dated CEOs: the newer wins. Two undated headquarters: listed.
        let old_ceo = fact(acme, "ceo", Some(ann), None, Some("2021-01-01"), "raw/sources/a.md").await;
        let new_ceo = fact(acme, "ceo", Some(bo), None, Some("2024-06-01"), "raw/sources/b.md").await;
        fact(acme, "headquarters", None, Some("Oslo"), None, "raw/sources/a.md").await;
        fact(acme, "headquarters", None, Some("Bergen"), None, "raw/sources/b.md").await;
        fact(acme2, "partner_of", Some(globex), None, None, "raw/sources/c.md").await;
        fact(acme2, "ceo", Some(bo), None, Some("2024-06-01"), "raw/sources/c.md").await;
        let checked = check_conflicts(&project).await.unwrap();
        assert_eq!((checked.closed, checked.opened), (1, 1), "{checked:?}");
        let until: Option<String> = client.query_one("SELECT valid_to FROM llmwiki_kg_facts WHERE id = $1", &[&old_ceo]).await.unwrap().get(0);
        assert_eq!(until.as_deref(), Some("2024-06-01"));
        let open = list_conflicts(&project, false).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].predicate, "headquarters");
        assert_eq!(check_conflicts(&project).await.unwrap().opened, 0, "listed once");
        // "Acme" and "Acme Corp" look like one company.
        let cands = duplicate_candidates(&project, 10).await.unwrap();
        assert_eq!(cands.len(), 1, "{cands:?}");
        assert_eq!(cands[0].signal, "suffix");
        let merged = merge_entities(&project, acme, acme2, "same company", "manual").await.unwrap();
        assert_eq!((merged.moved, merged.folded), (1, 1), "partner_of moves; the same CEO fact folds into Acme Corp's");
        let partner: i64 = client.query_one("SELECT subject_id FROM llmwiki_kg_facts WHERE project_key = $1 AND predicate = 'partner_of'", &[&key]).await.unwrap().get(0);
        assert_eq!(partner, acme);
        let sources: i64 = client.query_one("SELECT count(*) FROM llmwiki_kg_evidence WHERE fact_id = $1", &[&new_ceo]).await.unwrap().get(0);
        assert_eq!(sources, 2, "the folded fact's source now backs the kept fact");
        assert!(duplicate_candidates(&project, 10).await.unwrap().is_empty());
        let health1 = health(&project).await.unwrap();
        assert_eq!(health1["openConflicts"], json!(1));
        assert_eq!(health1["provenanceCoverage"], json!(100.0));
        assert_eq!(health1["merges"], json!(1));
        // Undo: "Acme" is back with its partner fact; not proposed again.
        let undone = unmerge(&project, merged.merge_id).await.unwrap();
        assert_eq!((undone.moved_back, undone.not_restored), (1, 1));
        let back: i64 = client.query_one("SELECT subject_id FROM llmwiki_kg_facts WHERE project_key = $1 AND predicate = 'partner_of'", &[&key]).await.unwrap().get(0);
        assert_eq!(back, undone.restored);
        assert!(duplicate_candidates(&project, 10).await.unwrap().is_empty(), "an undone merge is a decision");
        // Settling the headquarters by hand.
        let c = &list_conflicts(&project, false).await.unwrap()[0];
        let oslo = c.statements.iter().find(|s| s["value"] == json!("Oslo")).unwrap()["factId"].as_i64().unwrap();
        resolve_conflict(&project, c.id, oslo).await.unwrap();
        assert!(list_conflicts(&project, false).await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
