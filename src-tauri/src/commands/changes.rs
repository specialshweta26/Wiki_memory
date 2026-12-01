//! "What changed?" questions: a dated summary of how a project's documents
//! changed, built from what the source index already records.
//!
//! - Document versions: a newer document of the same family (a policy
//!   update, a new contract version) and the sections of the older one it
//!   replaces or confirms (`section_links`).
//! - Revisions of one file: re-imports of the same source, with the sections
//!   added, removed or changed (`llmwiki_source_revisions`).
//!
//! The summary is limited to the period the question names ("in 2025",
//! "since 1 November 2026", "between March and June 2026"), and is added to
//! the evidence ahead of the passages, which carry the details.

use std::collections::HashMap;

use tokio_postgres::Client;

use crate::agent::types::AgentReference;
use crate::commands::doc_versions::{parse_date, DocVersion};
use crate::commands::section_links::SectionLink;

/// Whether a question asks what changed, is new, or differs over time.
pub fn is_change_question(query: &str) -> bool {
    let q = format!(" {} ", query.to_lowercase().replace(['?', ',', '.', '!'], " "));
    const PHRASES: &[&str] = &[
        " what changed", " what has changed", " what's changed", " what have changed", " what is new", " what's new",
        " whats new", " what was updated", " what got updated", " what is different", " what's different",
        " changes ", " changed ", " change log", " changelog", " updates ", " difference", " differ ", " compared to",
        " what's updated", " revisions", " revised ", " amendments", " amended ",
    ];
    PHRASES.iter().any(|p| q.contains(p))
}

/// The period a question names, as inclusive ISO dates; `None` for an open
/// end. "in 2025" is the whole year; "since X" / "after X" starts at X;
/// "before X" / "until X" ends at X; two dates are a range.
pub fn question_period(query: &str) -> (Option<String>, Option<String>) {
    let lower = query.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let mut dates: Vec<(usize, String)> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let first = words[i].trim_matches(|c: char| !c.is_alphanumeric());
        let can_start = first.chars().next().is_some_and(|c| c.is_ascii_digit())
            || crate::commands::doc_versions::month_number(first).is_some();
        let mut found = None;
        for len in (1..=4).rev() {
            if !can_start {
                break;
            }
            if i + len > words.len() {
                continue;
            }
            let phrase = words[i..i + len].join(" ");
            if let Some(date) = parse_date(&phrase) {
                found = Some((len, date));
                break;
            }
        }
        if let Some((len, date)) = found {
            dates.push((i, date));
            i += len;
        } else {
            i += 1;
        }
    }
    let year = words.iter().find_map(|w| {
        let w = w.trim_matches(|c: char| !c.is_ascii_digit());
        (w.len() == 4 && (w.starts_with("19") || w.starts_with("20"))).then(|| w.to_string())
    });
    let before = |idx: usize, cue: &[&str]| idx > 0 && cue.contains(&words[idx - 1]);
    // "December 2026": that month.
    let month_year = words.windows(2).find_map(|pair| {
        let month = crate::commands::doc_versions::month_number(pair[0].trim_matches(|c: char| !c.is_alphanumeric()))?;
        let y = pair[1].trim_matches(|c: char| !c.is_ascii_digit());
        (y.len() == 4 && (y.starts_with("19") || y.starts_with("20"))).then(|| (y.to_string(), month))
    });
    match dates.as_slice() {
        [] if month_year.is_some() => {
            let (y, m) = month_year.unwrap();
            let last = match m {
                2 => if y.parse::<i32>().is_ok_and(|y| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0) { 29 } else { 28 },
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            (Some(format!("{y}-{m:02}-01")), Some(format!("{y}-{m:02}-{last:02}")))
        }
        [] => match year {
            Some(y) => (Some(format!("{y}-01-01")), Some(format!("{y}-12-31"))),
            None => (None, None),
        },
        [(idx, d)] => {
            if before(*idx, &["since", "after", "from"]) {
                (Some(d.clone()), None)
            } else if before(*idx, &["before", "until", "till", "by"]) {
                (None, Some(d.clone()))
            } else {
                (Some(d.clone()), Some(d.clone()))
            }
        }
        [(_, a), (_, b), ..] => {
            let (from, to) = if a <= b { (a, b) } else { (b, a) };
            (Some(from.clone()), Some(to.clone()))
        }
    }
}

fn in_period(date: Option<&str>, period: &(Option<String>, Option<String>)) -> bool {
    let Some(date) = date.map(|d| &d[..d.len().min(10)]) else {
        // Undated changes count only when the question names no period.
        return period.0.is_none() && period.1.is_none();
    };
    period.0.as_deref().is_none_or(|from| date >= from) && period.1.as_deref().is_none_or(|to| date <= to)
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The changes summary for a "what changed" question, or `None` when there
/// is nothing recorded in the period.
pub async fn change_reference(
    client: &Client,
    key: &str,
    query: &str,
    versions: &HashMap<String, DocVersion>,
    links: &[SectionLink],
) -> Result<Option<AgentReference>, String> {
    let period = question_period(query);
    let mut lines: Vec<(String, String)> = Vec::new();

    // Newer versions of a document replacing an older one.
    let mut pairs: Vec<(&String, &DocVersion, &String, &DocVersion)> = versions
        .iter()
        .filter_map(|(older, v)| {
            let newer = v.superseded_by.as_ref()?;
            Some((older, v, newer, versions.get(newer)?))
        })
        .collect();
    pairs.sort_by(|a, b| a.3.effective.cmp(&b.3.effective));
    for (older, old_v, newer, new_v) in pairs {
        if !in_period(new_v.effective.as_deref(), &period) {
            continue;
        }
        let mut text = format!(
            "{} ({}) updates {} ({}):",
            file_name(newer),
            new_v.label().unwrap_or_default(),
            file_name(older),
            old_v.label().unwrap_or_default()
        );
        let mut replaced = 0;
        let mut confirmed = 0;
        for link in links.iter().filter(|l| &l.older_source == older && &l.newer_source == newer) {
            if link.relation == "replaces" {
                replaced += 1;
                let section = |s: &str| if s.is_empty() { "(opening)".to_string() } else { format!("§ {s}") };
                text.push_str(&format!("\n- {} is replaced by {}", section(&link.older_section), section(&link.newer_section)));
            } else {
                confirmed += 1;
            }
        }
        if replaced == 0 {
            text.push_str("\n- The newer version supersedes the older one as a whole.");
        }
        if confirmed > 0 {
            text.push_str(&format!("\n- {confirmed} section(s) are confirmed unchanged."));
        }
        lines.push((new_v.effective.clone().unwrap_or_default(), text));
    }

    // Re-imports of the same file.
    let rows = client
        .query(
            "SELECT source_path, revision, effective_from, to_char(created_at, 'YYYY-MM-DD'), changes::text \
             FROM llmwiki_source_revisions WHERE project_key = $1 AND revision > 1 ORDER BY created_at",
            &[&key],
        )
        .await
        .map_err(|err| format!("revision lookup failed: {err}"))?;
    for row in rows {
        let source: String = row.get(0);
        let revision: i32 = row.get(1);
        let effective: Option<String> = row.get(2);
        let recorded: String = row.get(3);
        let when = effective.clone().unwrap_or(recorded);
        if !in_period(Some(&when), &period) {
            continue;
        }
        let changes: serde_json::Value = serde_json::from_str(&row.get::<_, String>(4)).unwrap_or_default();
        let list = |field: &str| -> String {
            changes
                .get(field)
                .and_then(|v| v.as_array())
                .map(|items| items.iter().filter_map(|i| i.as_str()).take(12).collect::<Vec<_>>().join("; "))
                .unwrap_or_default()
        };
        let mut text = format!("{} revision {revision} ({when}):", file_name(&source));
        for (field, label) in [("addedSections", "added"), ("changedSections", "changed"), ("removedSections", "removed")] {
            let items = list(field);
            if !items.is_empty() {
                text.push_str(&format!("\n- Sections {label}: {items}"));
            }
        }
        lines.push((when, text));
    }

    if lines.is_empty() {
        return Ok(None);
    }
    lines.sort_by(|a, b| a.0.cmp(&b.0));
    let period_label = match (&period.0, &period.1) {
        (Some(a), Some(b)) if a == b => format!(" on {a}"),
        (Some(a), Some(b)) => format!(" from {a} to {b}"),
        (Some(a), None) => format!(" since {a}"),
        (None, Some(b)) => format!(" up to {b}"),
        (None, None) => String::new(),
    };
    let snippet = format!(
        "Recorded document changes{period_label}, oldest first. The passages below hold the details.\n\n{}",
        lines.into_iter().map(|(_, t)| t).collect::<Vec<_>>().join("\n\n")
    );
    Ok(Some(AgentReference {
        title: format!("Document changes{period_label}"),
        path: "raw/sources".to_string(),
        kind: "source".to_string(),
        snippet: Some(snippet),
        score: Some(1.0),
        knowledge_context: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_change_questions() {
        assert!(is_change_question("What changed in the Northstar policies in December 2026?"));
        assert!(is_change_question("what's new since 1 November 2026"));
        assert!(is_change_question("How does the update differ from the baseline?"));
        assert!(!is_change_question("Who succeeded Chandragupta Maurya?"));
        assert!(!is_change_question("What is the return window?"));
    }

    #[test]
    fn reads_the_period_a_question_names() {
        assert_eq!(question_period("what changed in 2025"), (Some("2025-01-01".into()), Some("2025-12-31".into())));
        let since = question_period("what changed since 1 November 2026");
        assert_eq!(since, (Some("2026-11-01".into()), None));
        let range = question_period("changes between 1 March 2026 and 30 June 2026");
        assert_eq!(range, (Some("2026-03-01".into()), Some("2026-06-30".into())));
        assert_eq!(question_period("what changed"), (None, None));
        assert_eq!(question_period("What changed in December 2026?"), (Some("2026-12-01".into()), Some("2026-12-31".into())));
        assert_eq!(question_period("changes in February 2028"), (Some("2028-02-01".into()), Some("2028-02-29".into())));
    }

    #[test]
    fn filters_changes_to_the_period() {
        let year = (Some("2026-01-01".to_string()), Some("2026-12-31".to_string()));
        assert!(in_period(Some("2026-12-01"), &year));
        assert!(!in_period(Some("2025-12-01"), &year));
        assert!(!in_period(None, &year));
        assert!(in_period(None, &(None, None)));
    }
}
