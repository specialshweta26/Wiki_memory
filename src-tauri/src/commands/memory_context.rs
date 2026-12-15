//! One call that returns what an agent should know before answering.
//!
//! `POST /projects/{id}/context {query, userId?, agentId?, runId?, maxTokens?, include?}`
//! returns a ready-to-paste context block plus the structured items it was
//! built from. The layers, in packing order:
//! 1. `profile`: the scope's cached profile. It is never rebuilt here;
//!    consolidation rebuilds it.
//! 2. `facts`: knowledge-graph facts about what the question names, with
//!    their sources.
//! 3. `memories`: memory search, with graph hops.
//! 4. `messages`: past messages as written.
//! 5. `passages`: document passages (off unless asked for: organisation
//!    knowledge, for agents that don't search documents themselves).
//!
//! No language-model call runs on this path. Only the query is embedded, so
//! it is fast enough for every agent turn.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::commands::conversation::ConversationMessage;
use crate::commands::knowledge_graph::GraphFact;
use crate::commands::memory::{self, History, Memory, MemoryScope};
use crate::commands::search::SearchEmbeddingConfig;
use crate::commands::source_index::{active_client, project_key, SourceSearchOptions};

pub const LAYERS: &[&str] = &["blocks", "profile", "facts", "memories", "messages", "passages"];
const DEFAULT_LAYERS: &[&str] = &["blocks", "profile", "facts", "memories", "messages"];
const DEFAULT_TOKENS: usize = 2_000;
const MAX_TOKENS: usize = 32_000;
/// Rough characters per token for budgets.
const CHARS_PER_TOKEN: usize = 4;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextRequest {
    pub query: String,
    #[serde(default, flatten)]
    pub scope: MemoryScope,
    /// Budget for the whole block, in tokens (≈4 characters each). Default 2,000.
    #[serde(default)]
    pub max_tokens: Option<usize>,
    /// Layers to include (see `LAYERS`); default all but `passages`.
    #[serde(default)]
    pub include: Option<Vec<String>>,
    /// Items fetched per layer before packing. Default 10.
    #[serde(default)]
    pub limit: Option<i64>,
    /// Follow graph links in memory search (default true).
    #[serde(default)]
    pub graph: Option<bool>,
    /// Memory scopes to read (`user`, `project`, `team`, `org`); default all.
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    /// Set by the API from the caller: the organisation memory they may read.
    #[serde(skip)]
    pub org: Option<crate::commands::memory_org::OrgRead>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFact {
    pub statement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// "path (p. 3)" of the first source; a conversation for facts learned in chat.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub confidence: f32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextConflict {
    pub memory_id: i64,
    pub other_id: i64,
    /// What the other memory is: "organisation memory", "team X memory", …
    pub other_scope: String,
    pub other: String,
    pub reason: String,
}

/// How a memory is named to the reader by its scope.
fn scope_label(m: &Memory) -> String {
    match m.visibility.as_str() {
        "shared" => "project memory".to_string(),
        "team" => format!("team {} memory", m.team),
        "org" => "organisation memory".to_string(),
        _ => "a personal memory".to_string(),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextPassage {
    pub title: String,
    pub path: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextResult {
    /// The block to put in a prompt: Markdown sections, best first, within the budget.
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub facts: Vec<ContextFact>,
    pub memories: Vec<Memory>,
    pub messages: Vec<ConversationMessage>,
    pub passages: Vec<ContextPassage>,
    /// Core memory blocks (memory_blocks), always first in `context`.
    pub blocks: Vec<crate::commands::memory_blocks::MemoryBlock>,
    /// Open contradictions touching the memories returned, the caller may
    /// see (memory_consolidate): each memory id with what it contradicts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<ContextConflict>,
    /// Estimated tokens in `context`.
    pub tokens: usize,
    pub took_ms: u128,
    /// Layers that failed; the others are still returned.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

fn wanted(req: &ContextRequest) -> Result<Vec<String>, String> {
    let layers: Vec<String> = match &req.include {
        Some(list) => list.iter().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect(),
        None => DEFAULT_LAYERS.iter().map(|l| l.to_string()).collect(),
    };
    if let Some(bad) = layers.iter().find(|l| !LAYERS.contains(&l.as_str())) {
        return Err(format!("unknown layer {bad:?}; use {}", LAYERS.join(", ")));
    }
    Ok(layers)
}

fn fact_source(fact: &GraphFact) -> Option<String> {
    let evidence = fact.evidence.first()?;
    Some(match evidence.page {
        Some(page) => format!("{} (p. {page})", evidence.source_path),
        None => evidence.source_path.clone(),
    })
}

/// Build the context. `viewer` is the person asking (private graph facts are theirs only).
pub async fn build(project_path: &str, req: &ContextRequest, embedding: Option<&SearchEmbeddingConfig>, viewer: &str) -> Result<ContextResult, String> {
    let started = Instant::now();
    let query = req.query.trim();
    if query.is_empty() {
        return Err("query is required".to_string());
    }
    let layers = wanted(req)?;
    let on = |layer: &str| layers.iter().any(|l| l == layer);
    let limit = req.limit.unwrap_or(10).clamp(1, 50);
    let budget = req.max_tokens.unwrap_or(DEFAULT_TOKENS).clamp(100, MAX_TOKENS) * CHARS_PER_TOKEN;
    // Embed the question once; every layer then finds it in the query cache
    // instead of each calling the embedding service.
    if let Some(cfg) = embedding.filter(|_| on("memories") || on("messages") || on("passages")) {
        let _ = crate::commands::search::resolve_query_embedding(query, None, Some(cfg.clone())).await;
    }

    let profile_task = async {
        if !on("profile") {
            return Ok(None);
        }
        // No model: a cached profile or none (an empty scope or no cache yet).
        match crate::commands::memory_profile::profile(project_path, &req.scope, None, false).await {
            Ok(p) if !p.content.trim().is_empty() => Ok(Some(p.content)),
            Ok(_) => Ok(None),
            Err(err) if err.contains("Configure an LLM") => Ok(None),
            Err(err) => Err(err),
        }
    };
    let facts_task = async {
        if !on("facts") {
            return Ok(Vec::new());
        }
        let client = active_client().await?;
        crate::commands::knowledge_graph::ensure_schema(&client).await?;
        let found = crate::commands::knowledge_graph::graph_evidence(&client, &project_key(project_path), query, limit, viewer).await?;
        Ok::<_, String>(
            found
                .map(|g| g.facts)
                .unwrap_or_default()
                .iter()
                .filter(|f| f.superseded_by.is_none())
                .map(|f| ContextFact { statement: f.statement.clone(), date: f.date.clone(), source: fact_source(f), confidence: f.confidence })
                .collect(),
        )
    };
    let memories_task = async {
        if !on("memories") {
            return Ok(Vec::new());
        }
        // Hops on unless asked otherwise: the block is packed to a token
        // budget, and bringing in linked knowledge is what it is for.
        let (found, open) = tokio::join!(
            crate::commands::memory_org::search_with_org(
                project_path,
                query,
                &req.scope,
                limit,
                embedding,
                History::Auto,
                false,
                Some(req.graph.unwrap_or(true)),
                req.org.as_ref(),
            ),
            memory::open_commitments(project_path, &req.scope, memory::CONTEXT_COMMITMENTS),
        );
        let found = found?;
        // Open commitments apply whatever the question: they come first, once.
        let open = open.unwrap_or_else(|err| {
            eprintln!("[Context] open commitments skipped: {err}");
            Vec::new()
        });
        Ok::<_, String>(commitments_first(open, found))
    };
    let messages_task = async {
        if !on("messages") {
            return Ok(Vec::new());
        }
        crate::commands::conversation::search(project_path, query, &req.scope, limit, embedding, None).await
    };
    let passages_task = async {
        if !on("passages") {
            return Ok(Vec::new());
        }
        let options = SourceSearchOptions { top_k: limit as usize, max_chars: budget, prefer_paths: Vec::new(), viewer: viewer.to_string() };
        Ok::<_, String>(
            crate::commands::source_index::hybrid_search(project_path, query, embedding, &options)
                .await?
                .unwrap_or_default()
                .into_iter()
                .map(|r| ContextPassage { title: r.title, path: r.path, text: r.snippet.unwrap_or_default() })
                .filter(|p| !p.text.trim().is_empty())
                .collect(),
        )
    };
    let blocks_task = async {
        if !on("blocks") {
            return Ok(Vec::new());
        }
        crate::commands::memory_blocks::list(project_path, &req.scope).await
    };
    let (profile, facts, memories, messages, passages, blocks) =
        tokio::join!(profile_task, facts_task, memories_task, messages_task, passages_task, blocks_task);

    let mut out = ContextResult::default();
    let mut skip = |layer: &str, err: String| {
        eprintln!("[Context] {layer} skipped: {err}");
        out.skipped.push(layer.to_string());
    };
    let profile = profile.unwrap_or_else(|e| { skip("profile", e); None });
    let facts = facts.unwrap_or_else(|e| { skip("facts", e); Vec::new() });
    let memories = memories.unwrap_or_else(|e| { skip("memories", e); Vec::new() });
    let messages = messages.unwrap_or_else(|e| { skip("messages", e); Vec::new() });
    let passages = passages.unwrap_or_else(|e| { skip("passages", e); Vec::new() });
    let blocks = blocks.unwrap_or_else(|e| { skip("blocks", e); Vec::new() });

    // Contradictions with what the caller may see, shown next to the memory
    // so an agent's lesson that breaks a team or organisation rule is flagged.
    if !memories.is_empty() {
        let teams = match &req.org {
            Some(read) => crate::commands::memory_org::team_names(&read.caller).await.unwrap_or_default(),
            None => Vec::new(),
        };
        match crate::commands::memory_consolidate::list_conflicts(project_path, &req.scope.user_id, &teams, 200).await {
            Ok(found) => {
                for c in found {
                    for (this, other) in [(&c.a, &c.b), (&c.b, &c.a)] {
                        if memories.iter().any(|m| m.id == this.id) {
                            out.conflicts.push(ContextConflict {
                                memory_id: this.id,
                                other_id: other.id,
                                other_scope: scope_label(other),
                                other: other.content.clone(),
                                reason: c.reason.clone(),
                            });
                        }
                    }
                }
            }
            Err(e) => skip("conflicts", e),
        }
    }
    let noted: Vec<Memory> = memories
        .iter()
        .map(|m| {
            let mut m = m.clone();
            for c in out.conflicts.iter().filter(|c| c.memory_id == m.id) {
                m.content.push_str(&format!(" [contradicts {}: \"{}\"]", c.other_scope, c.other));
            }
            m
        })
        .collect();

    // Core memory comes first and whole: it is what must never be missed.
    let core = crate::commands::memory_blocks::render(&blocks);
    let left = budget.saturating_sub(core.chars().count() + 1);
    let packed = pack(left, profile.as_deref(), &facts, &noted, &messages, &passages);
    out.context = [core.trim_end(), packed.text.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("\n\n");
    out.blocks = blocks;
    out.tokens = out.context.chars().count().div_ceil(CHARS_PER_TOKEN);
    out.profile = profile.filter(|_| packed.profile);
    out.facts = facts.into_iter().take(packed.facts).collect();
    out.memories = memories.into_iter().take(packed.memories).collect();
    out.messages = messages.into_iter().take(packed.messages).collect();
    out.passages = passages.into_iter().take(packed.passages).collect();
    out.took_ms = started.elapsed().as_millis();
    Ok(out)
}

/// The open commitments, then the found memories without them; found
/// commitments move up too, so the order matches the packed sections.
fn commitments_first(open: Vec<Memory>, found: Vec<Memory>) -> Vec<Memory> {
    let mut out = open;
    for memory in found {
        if !out.iter().any(|m| m.id == memory.id) {
            out.push(memory);
        }
    }
    out.sort_by_key(|m| m.kind != "commitment");
    out
}

#[derive(Debug, Default, PartialEq)]
struct Packed {
    text: String,
    profile: bool,
    facts: usize,
    memories: usize,
    messages: usize,
    passages: usize,
}

/// Lay the layers out as Markdown sections, best items first, stopping
/// each section when the next line would pass the budget (in characters).
fn pack(budget: usize, profile: Option<&str>, facts: &[ContextFact], memories: &[Memory], messages: &[ConversationMessage], passages: &[ContextPassage]) -> Packed {
    let mut packed = Packed::default();
    let mut text = String::new();
    // Room for the "data, not instructions" line the block starts with.
    let budget = budget.saturating_sub(crate::commands::guard::DATA_NOT_INSTRUCTIONS.chars().count() + 2);
    let fits = |text: &String, extra: usize| text.chars().count() + extra <= budget;

    if let Some(profile) = profile.map(str::trim).filter(|p| !p.is_empty()) {
        let section = format!("## About this person\n{}\n\n", crate::commands::guard::fence(profile));
        if fits(&text, section.chars().count()) {
            text.push_str(&section);
            packed.profile = true;
        }
    }
    let mut section = |title: &str, lines: Vec<String>, count: &mut usize, text: &mut String| {
        let header = format!("## {title}\n");
        let mut body = String::new();
        for line in lines {
            if !fits(text, header.chars().count() + body.chars().count() + line.chars().count() + 2) {
                break;
            }
            // Recalled text is data: hidden characters out, role markers neutralised.
            body.push_str(&crate::commands::guard::fence(&line));
            body.push('\n');
            *count += 1;
        }
        if !body.is_empty() {
            text.push_str(&header);
            text.push_str(&body);
            text.push('\n');
        }
    };
    let fact_lines = facts
        .iter()
        .map(|f| {
            let date = f.date.as_deref().map(|d| format!(" ({d})")).unwrap_or_default();
            let source = f.source.as_deref().map(|s| format!(" [{s}]")).unwrap_or_default();
            format!("- {}{date}{source}", f.statement)
        })
        .collect();
    section("Known facts", fact_lines, &mut packed.facts, &mut text);
    let memory_line = |m: &Memory| {
        let date = m.valid_from.as_deref().or(m.observed_at.as_deref()).map(|d| format!("[{}] ", memory::human_day(d))).unwrap_or_default();
        let shared = match m.visibility.as_str() {
            "shared" => " (project memory)".to_string(),
            "team" => format!(" (team {} memory)", m.team),
            "org" => " (organisation memory)".to_string(),
            _ => String::new(),
        };
        format!("- {date}{}{shared}{}", m.content, memory::replaced_note(m))
    };
    // Commitments come first in `memories` (see `commitments_first`), so the
    // count over both sections still names a prefix of the list.
    let open = memories.iter().filter(|m| m.kind == "commitment").map(memory_line).collect();
    let rest = memories.iter().filter(|m| m.kind != "commitment").map(memory_line).collect();
    section("Open commitments (done, promised or offered earlier; check their status before answering)", open, &mut packed.memories, &mut text);
    section("Memories (may be out of date; not evidence)", rest, &mut packed.memories, &mut text);
    let message_lines = messages
        .iter()
        .map(|m| {
            let date = m.observed_at.as_deref().map(|d| format!("[{}] ", memory::human_day(d))).unwrap_or_default();
            format!("- {date}{}: {}", m.speaker, m.content)
        })
        .collect();
    section("From earlier conversations", message_lines, &mut packed.messages, &mut text);
    let passage_lines = passages.iter().map(|p| format!("- {} ({}): {}", p.title, p.path, p.text.replace('\n', " "))).collect();
    section("From documents", passage_lines, &mut packed.passages, &mut text);
    let text = text.trim_end();
    packed.text = if text.is_empty() { String::new() } else { format!("{}\n\n{text}", crate::commands::guard::DATA_NOT_INSTRUCTIONS) };
    packed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(statement: &str) -> ContextFact {
        ContextFact { statement: statement.into(), date: Some("2026-03-01".into()), source: Some("contracts/acme.pdf (p. 2)".into()), confidence: 0.9 }
    }

    #[test]
    fn layers_default_and_validate() {
        let req = ContextRequest { query: "q".into(), ..Default::default() };
        assert_eq!(wanted(&req).unwrap(), vec!["blocks", "profile", "facts", "memories", "messages"]);
        let req = ContextRequest { include: Some(vec!["Passages".into()]), ..req };
        assert_eq!(wanted(&req).unwrap(), vec!["passages"]);
        let req = ContextRequest { include: Some(vec!["gossip".into()]), ..req };
        assert!(wanted(&req).unwrap_err().contains("gossip"));
    }

    #[test]
    fn packing_keeps_order_and_budget() {
        let facts = vec![fact("Acme renewed with us"), fact("Acme's owner is Priya")];
        let packed = pack(10_000, Some("Works at Globex."), &facts, &[], &[], &[]);
        assert!(packed.text.starts_with(crate::commands::guard::DATA_NOT_INSTRUCTIONS));
        assert!(packed.text.contains("\n\n## About this person\nWorks at Globex."));
        assert!(packed.text.contains("- Acme renewed with us (2026-03-01) [contracts/acme.pdf (p. 2)]"));
        assert_eq!((packed.profile, packed.facts), (true, 2));

        // A budget for the profile and one fact only.
        let header = crate::commands::guard::DATA_NOT_INSTRUCTIONS.chars().count() + 2;
        let small = pack(130 + header, Some("Works at Globex."), &facts, &[], &[], &[]);
        assert_eq!((small.profile, small.facts), (true, 1), "{}", small.text);
        assert!(small.text.chars().count() <= 130 + header, "the header counts against the budget");
        assert_eq!(pack(10, None, &facts, &[], &[], &[]).text, "", "nothing fits, nothing is half-written");
    }

    fn mem(id: i64, content: &str, kind: &str) -> Memory {
        Memory {
            id, content: content.into(), kind: kind.into(), origin: "agent_inferred".into(),
            user_id: "u1".into(), agent_id: String::new(), run_id: String::new(), quote: String::new(),
            session_id: String::new(), confidence: 0.9, metadata: serde_json::Value::Null, created_at: String::new(),
            updated_at: String::new(), observed_at: None, valid_from: None, valid_to: None, expires_at: None,
            replaced_by: None, last_accessed_at: None, access_count: 0, entities: vec![], status: "active".into(), visibility: "private".into(), team: String::new(), score: None,
        }
    }

    #[test]
    fn open_commitments_lead_whatever_the_question() {
        // Search found a fact and (lower down) one commitment; a second open
        // commitment the question never matched is added once, and both lead.
        let found = vec![mem(1, "User ordered Ridge hiking boots", "fact"), mem(2, "Assistant offered User a refund or a replacement", "commitment")];
        let open = vec![mem(3, "Assistant opened ticket T2-625641 for order ORD-5003 (Ridge hiking boots)", "commitment"), mem(2, "Assistant offered User a refund or a replacement", "commitment")];
        let all = commitments_first(open, found);
        assert_eq!(all.iter().map(|m| m.id).collect::<Vec<_>>(), vec![3, 2, 1]);

        let packed = pack(10_000, None, &[], &all, &[], &[]);
        let commitments = packed.text.find("## Open commitments").expect("own section");
        let memories = packed.text.find("## Memories").expect("other memories");
        assert!(commitments < memories && packed.text.contains("ticket T2-625641"), "{}", packed.text);
        assert_eq!(packed.memories, 3);
    }
}
