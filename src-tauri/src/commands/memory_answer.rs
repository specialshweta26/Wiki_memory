//! Answering a question from memory: what people said and what was learned
//! about them, across conversations.
//!
//! 1. Plan the searches: a question that combines several people, events
//!    or periods ("What did Jon and Gina both do after losing their jobs?")
//!    is split into up to three searches; the question itself is always one
//!    of them.
//! 2. Run each search over memories (the gist) and the messages as written
//!    (the details), in parallel, and merge the results by rank (RRF).
//! 3. Answer from that evidence. The answer may infer what the evidence
//!    implies without stating it ("likely ..."), and says it does not know
//!    only when nothing relates.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::agent::provider::{LlmClient, LlmConfig};
use crate::commands::conversation::{self, ConversationMessage};
use crate::commands::memory::{self, Memory, MemoryScope};
use crate::commands::search::SearchEmbeddingConfig;

const RRF_K: f64 = 60.0;
const MAX_QUERIES: usize = 3;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryAnswer {
    pub answer: String,
    /// The searches run (the question first).
    pub queries: Vec<String>,
    pub memories: Vec<Memory>,
    pub messages: Vec<ConversationMessage>,
}

const PLAN_SYSTEM: &str = "You plan searches over a person's long-term memory (facts and past messages). \
Split the question into at most 3 short search queries, one per person, event, object or period it combines, \
so that each fact it needs can be found on its own. A simple question needs only itself. \
Reply with JSON only: {\"queries\": [\"...\"]}";

const ANSWER_SYSTEM: &str = "You answer questions about people and their past conversations, using only the \
memories and messages given. Memories summarise what was said; messages are quoted as written, each with the \
date it was said in brackets and the message before it.\n\
- Resolve relative dates (\"last week\", \"next month\") against the date the message was said, and give \
absolute dates.\n\
- Combine facts from different memories and messages when the question needs it.\n\
- When the evidence implies an answer without stating it (\"Would she…?\", \"Is he likely to…?\"), give the \
most likely answer, starting with \"Likely\", and a few words of why.\n\
- Say you do not know only when nothing given relates to the question.\n\
- Answer briefly: a few words or one sentence.";

#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    queries: Vec<String>,
}

/// The searches for a question: the question itself, plus the parts the
/// model splits off. On any planning failure, the question alone.
async fn plan_queries(question: &str, llm: &LlmClient) -> Vec<String> {
    let mut queries = vec![question.trim().to_string()];
    if let Ok(raw) = llm.generate_text(PLAN_SYSTEM, question, &[]).await {
        if let (Some(start), Some(end)) = (raw.find('{'), raw.rfind('}')) {
            if let Ok(plan) = serde_json::from_str::<Plan>(&raw[start..=end]) {
                for q in plan.queries {
                    let q = q.trim().to_string();
                    if !q.is_empty() && !queries.iter().any(|x| x.eq_ignore_ascii_case(&q)) {
                        queries.push(q);
                    }
                }
            }
        }
    }
    queries.truncate(MAX_QUERIES + 1);
    queries
}

/// Merge several ranked lists by reciprocal rank; `key` identifies an item.
fn fuse<T: Clone, K: std::hash::Hash + Eq>(lists: Vec<Vec<T>>, key: impl Fn(&T) -> K, limit: usize) -> Vec<T> {
    let mut scores: HashMap<K, (f64, T)> = HashMap::new();
    for list in lists {
        for (rank, item) in list.into_iter().enumerate() {
            let entry = scores.entry(key(&item)).or_insert((0.0, item));
            entry.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
        }
    }
    let mut ranked: Vec<(f64, T)> = scores.into_values().collect();
    ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    ranked.into_iter().take(limit).map(|(_, item)| item).collect()
}

fn evidence_prompt(question: &str, memories: &[Memory], messages: &[ConversationMessage]) -> String {
    let mut prompt = String::from("Memories:\n");
    if memories.is_empty() {
        prompt.push_str("(none)\n");
    }
    for m in memories {
        prompt.push_str(&format!("- {}\n", m.content));
    }
    prompt.push_str("\nMessages:\n");
    if messages.is_empty() {
        prompt.push_str("(none)\n");
    }
    for m in messages {
        if !m.context.is_empty() {
            prompt.push_str(&format!("  (after {})\n", m.context.chars().take(200).collect::<String>()));
        }
        prompt.push_str(&format!("- {}: {}\n", m.speaker, m.content.chars().take(800).collect::<String>()));
    }
    prompt.push_str(&format!("\nQuestion: {question}\nAnswer:"));
    prompt
}

/// Answer a question from the memories and messages in `scope`.
/// `plan`: split the question into several searches (one extra model call).
pub async fn answer(
    project_path: &str,
    question: &str,
    scope: &MemoryScope,
    limit: i64,
    plan: bool,
    llm: &LlmConfig,
    embedding: Option<&SearchEmbeddingConfig>,
) -> Result<MemoryAnswer, String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("question is required".to_string());
    }
    let client = LlmClient::new(llm.clone())?;
    let limit = limit.clamp(1, 50);
    let search = |q: String| async move {
        tokio::join!(
            memory::search_memories(project_path, &q, scope, limit, embedding),
            conversation::search(project_path, &q, scope, limit, embedding, None)
        )
    };
    // The question's own search runs while the plan is made; only the
    // searches the plan adds wait for it.
    let (first, queries) = tokio::join!(search(question.to_string()), async {
        if plan { plan_queries(question, &client).await } else { vec![question.to_string()] }
    });
    let more = futures::future::join_all(queries.iter().skip(1).cloned().map(search)).await;
    let mut memory_lists = Vec::new();
    let mut message_lists = Vec::new();
    for (memories, messages) in std::iter::once(first).chain(more) {
        memory_lists.push(memories?);
        message_lists.push(messages.unwrap_or_default());
    }
    let memories = fuse(memory_lists, |m: &Memory| m.id, limit as usize);
    let messages = fuse(message_lists, |m: &ConversationMessage| m.id, limit as usize);
    let answer = client.generate_text(ANSWER_SYSTEM, &evidence_prompt(question, &memories, &messages), &[]).await?;
    Ok(MemoryAnswer { answer: answer.trim().to_string(), queries, memories, messages })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fusion_rewards_items_found_by_several_searches() {
        let merged = fuse(vec![vec!["a", "b", "c"], vec!["c", "d"], vec!["c"]], |s: &&str| s.to_string(), 3);
        assert_eq!(merged[0], "c", "found by all three searches");
        assert_eq!(merged.len(), 3);
    }

    #[test]
    fn evidence_lists_memories_and_messages_with_context() {
        let message = ConversationMessage {
            id: 1,
            session_id: "s".into(),
            speaker: "Melanie".into(),
            content: "[8 May 2023] He hid his bone in my slipper!".into(),
            context: "Caroline: What did he do?".into(),
            score: 1.0,
        };
        let prompt = evidence_prompt("Where did Oliver hide his bone?", &[], &[message]);
        assert!(prompt.contains("Memories:\n(none)"));
        assert!(prompt.contains("(after Caroline: What did he do?)"));
        assert!(prompt.contains("- Melanie: [8 May 2023] He hid his bone in my slipper!"));
        assert!(prompt.ends_with("Question: Where did Oliver hide his bone?\nAnswer:"));
    }
}
