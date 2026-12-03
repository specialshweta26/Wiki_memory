//! Answering a question from memory: what people said and what was learned
//! about them, across conversations.
//!
//! 1. Plan the searches, without a model call: a question that names
//!    several people or things ("What did Jon and Gina both do after losing
//!    their jobs?") also gets one search per name; the question itself is
//!    always one. List-style questions ("What activities has Melanie done?",
//!    "How many…") gather twice as much evidence.
//! 2. Run each search over memories (the gist) and the messages as written
//!    (the details), in parallel, and merge the results by rank (RRF).
//! 3. Answer from that evidence. The answer may infer what the evidence
//!    implies without stating it ("likely ..."), and says it does not know
//!    only when nothing relates.

use std::collections::HashMap;

use serde::Serialize;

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

const ANSWER_SYSTEM: &str = "You answer questions about people and their past conversations, using only the \
memories and messages given. Memories summarise what was said, each with the date it happened or became true in \
brackets; messages are quoted as written, each with the date it was said in brackets and the message before it.\n\
- A memory marked \"no longer current\" was true until that date and then replaced: use it for questions about \
the past, and the current memory for questions about now.\n\
- Resolve relative dates (\"last week\", \"next month\") against the date the message was said, and give \
absolute dates.\n\
- Combine facts from different memories and messages when the question needs it.\n\
- When the evidence implies an answer without stating it (\"Would she…?\", \"Is he likely to…?\"), give the \
most likely answer, starting with \"Likely\", and a few words of why.\n\
- Say you do not know only when nothing given relates to the question.\n\
- Answer briefly: a few words or one sentence.";

const QUESTION_WORDS: &[&str] = &[
    "What", "When", "Where", "Who", "Whom", "Whose", "Which", "Why", "How", "Did", "Does", "Do", "Is", "Are", "Was",
    "Were", "Has", "Have", "Had", "Would", "Could", "Should", "Can", "Will", "Might", "May", "I", "The", "A", "An",
    "In", "On", "At", "For", "And", "Or", "But", "If", "After", "Before", "Since", "During", "January", "February",
    "March", "April", "June", "July", "August", "September", "October", "November", "December", "Monday",
    "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday",
];

/// Names in a question: capitalised words that are not question words,
/// months or days, in order, without repeats ("Jon", "Gina").
fn names(question: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in question.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’')) {
        let word = word.trim_end_matches("'s").trim_end_matches("’s");
        let capital = word.chars().next().is_some_and(|c| c.is_uppercase());
        if capital && word.chars().count() > 1 && !QUESTION_WORDS.contains(&word) && !out.iter().any(|n| n == word) {
            out.push(word.to_string());
        }
    }
    out
}

/// The searches for a question: the question itself, and when it names
/// several people or things, the question once per name with the other
/// names left out.
fn plan_queries(question: &str) -> Vec<String> {
    let mut queries = vec![question.trim().to_string()];
    let names = names(question);
    if names.len() >= 2 {
        for name in names.iter().take(MAX_QUERIES) {
            let mut q = question.to_string();
            for other in names.iter().filter(|n| *n != name) {
                q = q.replace(other.as_str(), " ");
            }
            let q = q.split_whitespace().collect::<Vec<_>>().join(" ").replace(" and ?", "?").replace(" and and ", " and ");
            if !queries.contains(&q) {
                queries.push(q);
            }
        }
    }
    queries
}

/// List-style questions gather items from many conversations and need more
/// evidence: "What activities has Melanie done?", "Which books…", "How many…".
fn wants_list(question: &str) -> bool {
    let q = format!(" {} ", question.to_lowercase());
    const CUES: &[&str] = &[
        " how many ", " both ", " all ", " every ", " ever ", " list ", " activities ", " things ", " kinds of ", " types of ",
        " books ", " places ", " events ", " hobbies ", " pets ", " games ", " instruments ", " countries ", " cities ",
        " artists ", " bands ", " sports ", " foods ", " ways ", " items ", " gifts ", " trips ", " projects ",
    ];
    CUES.iter().any(|cue| q.contains(cue)) || (q.starts_with(" which ") && q.contains("s "))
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
        let date = m.valid_from.as_deref().or(m.observed_at.as_deref()).map(|d| format!("[{}] ", memory::human_day(d))).unwrap_or_default();
        prompt.push_str(&format!("- {date}{}{}\n", m.content, memory::replaced_note(m)));
    }
    prompt.push_str("\nMessages:\n");
    if messages.is_empty() {
        prompt.push_str("(none)\n");
    }
    for m in messages {
        if !m.context.is_empty() {
            prompt.push_str(&format!("  (after {})\n", m.context.chars().take(200).collect::<String>()));
        }
        // Messages usually carry their date already; add it when they don't.
        let date = match (&m.observed_at, memory::leading_date(&m.content)) {
            (Some(said), None) => format!("[{}] ", memory::human_day(said)),
            _ => String::new(),
        };
        prompt.push_str(&format!("- {}: {date}{}\n", m.speaker, m.content.chars().take(800).collect::<String>()));
    }
    prompt.push_str(&format!("\nQuestion: {question}\nAnswer:"));
    prompt
}

/// Answer a question from the memories and messages in `scope`.
/// `plan`: also search once per name the question mentions.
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
    let limit = if wants_list(question) { (limit * 2).clamp(1, 80) } else { limit.clamp(1, 50) };
    let search = |q: String| async move {
        tokio::join!(
            // Replaced memories too: the prompt marks them, and questions
            // about the past need them.
            memory::search_memories_with(project_path, &q, scope, limit, embedding, memory::History::All),
            conversation::search(project_path, &q, scope, limit, embedding, None)
        )
    };
    let queries = if plan { plan_queries(question) } else { vec![question.to_string()] };
    let (first, more) = tokio::join!(
        search(question.to_string()),
        futures::future::join_all(queries.iter().skip(1).cloned().map(search))
    );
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
    fn splits_questions_that_name_several_people() {
        assert_eq!(names("What did Jon and Gina both do after losing their jobs in March?"), vec!["Jon", "Gina"]);
        let q = plan_queries("What did Jon and Gina both do after losing their jobs?");
        assert_eq!(q.len(), 3, "{q:?}");
        assert!(q[1].contains("Jon") && !q[1].contains("Gina"), "{q:?}");
        assert!(q[2].contains("Gina") && !q[2].contains("Jon"), "{q:?}");
        assert_eq!(plan_queries("Where did Oliver hide his bone?").len(), 1);
        assert_eq!(names("When did Melanie's kids visit Paris?"), vec!["Melanie", "Paris"]);
    }

    #[test]
    fn recognises_list_questions() {
        assert!(wants_list("What activities has Melanie done with her family?"));
        assert!(wants_list("How many times has John been to Paris?"));
        assert!(wants_list("Which books did Caroline recommend?"));
        assert!(!wants_list("Where did Oliver hide his bone?"));
        assert!(!wants_list("When did Melanie go camping?"));
    }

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
            observed_at: Some("2023-05-08T13:56:00Z".into()),
        };
        let prompt = evidence_prompt("Where did Oliver hide his bone?", &[], &[message.clone()]);
        assert!(prompt.contains("Memories:\n(none)"));
        assert!(prompt.contains("(after Caroline: What did he do?)"));
        assert!(prompt.contains("- Melanie: [8 May 2023] He hid his bone in my slipper!"), "no second date when it has one");
        let undated = ConversationMessage { content: "He hid his bone in my slipper!".into(), ..message };
        let prompt = evidence_prompt("Where did Oliver hide his bone?", &[], &[undated]);
        assert!(prompt.contains("- Melanie: [8 May 2023] He hid his bone in my slipper!"), "dated from when it was said");
        assert!(prompt.ends_with("Question: Where did Oliver hide his bone?\nAnswer:"));
    }

    #[test]
    fn evidence_dates_memories_and_marks_replaced_ones() {
        let memory = |id: i64, text: &str, from: &str, to: Option<&str>| Memory {
            id, content: text.into(), kind: "fact".into(), origin: "agent_inferred".into(), user_id: String::new(),
            agent_id: String::new(), run_id: String::new(), quote: String::new(), session_id: String::new(),
            confidence: 0.6, metadata: serde_json::Value::Null, created_at: "2026-12-03T00:00:00Z".into(),
            updated_at: "2026-12-03T00:00:00Z".into(), observed_at: Some(from.into()), valid_from: Some(from.into()),
            valid_to: to.map(str::to_string), expires_at: None, replaced_by: None, last_accessed_at: None,
            access_count: 0, score: None,
        };
        let prompt = evidence_prompt(
            "Where did she work before Globex?",
            &[
                memory(1, "Caroline works at Acme", "2021-09-01T00:00:00Z", Some("2024-03-01T00:00:00Z")),
                memory(2, "Caroline works at Globex", "2024-03-01T00:00:00Z", None),
            ],
            &[],
        );
        assert!(prompt.contains("- [1 September 2021] Caroline works at Acme (no longer current since 1 March 2024)"), "{prompt}");
        assert!(prompt.contains("- [1 March 2024] Caroline works at Globex\n"), "{prompt}");
        assert!(ANSWER_SYSTEM.contains("no longer current"));
    }
}
